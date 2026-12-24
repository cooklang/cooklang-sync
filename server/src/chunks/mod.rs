use multer::Multipart;
use rocket::data::{Data, Limits};
use rocket::fairing::AdHoc;
use rocket::response::content::RawText;
use rocket::tokio::fs;

use rocket::async_stream::stream;

use rocket::futures::Stream;
use rocket::http::{ContentType, Header, Status};
use rocket::tokio::fs::File;

use crate::auth::EntitledUser;
use crate::chunk_id::ChunkId;
use crate::metadata::db::LazyDb;

mod quota;
mod request;
mod response;
mod store;

use crate::chunks::request::RawContentType;

/// Stores chunks other uploads and downloads share, so nothing a client sends
/// is trusted: content is only stored under the id it hashes to, and a chunk
/// that is stored intact is never replaced (see `store`).
#[post("/upload", format = "multipart/form-data", data = "<upload>")]
async fn upload_chunks(
    user: EntitledUser,
    content_type: RawContentType<'_>,
    limits: &Limits,
    db: LazyDb<'_>,
    upload: Data<'_>,
) -> Result<(), Status> {
    let boundary = multer::parse_boundary(content_type.0).map_err(|_| Status::BadRequest)?;
    let limit = limits.get("data-form").unwrap_or(Limits::DATA_FORM);
    let upload_stream = upload.open(limit);
    let mut multipart = Multipart::new(tokio_util::io::ReaderStream::new(upload_stream), boundary);

    let mut received = Vec::new();
    let mut outcome = Ok(());

    while let Ok(Some(field)) = multipart.next_field().await {
        let chunk_id = match field.name().and_then(ChunkId::parse) {
            Some(id) => id.id().to_owned(),
            None => {
                warn!("rejecting chunk upload with invalid chunk id");
                outcome = Err(Status::BadRequest);
                break;
            }
        };

        if chunk_id.is_empty() {
            continue;
        }

        match field.bytes().await {
            Ok(content) => received.push((chunk_id, content)),
            Err(e) => {
                error!("Error reading chunk {:?}", e);
                outcome = Err(Status::BadRequest);
                break;
            }
        }
    }

    // What arrived whole is kept even if the rest did not. A first sync can
    // send more than fits in one request, and gets through because every
    // attempt leaves fewer chunks to send.
    store::store(user.id, &db, received).await?;
    outcome
}

/// Downloads chunk from a storage
// TODO batch download
// TODO does it need to check that user can access chunk?
#[get("/<id>")]
async fn retrieve(_user: EntitledUser, id: ChunkId<'_>) -> Option<RawText<File>> {
    if id.is_empty() {
        None
    } else {
        File::open(id.file_path()).await.map(RawText).ok()
    }
}

use rocket::form::Form;

use rocket_multipart::{MultipartSection, MultipartStream};

/// A section body that fails on first read. Yielded when a chunk vanishes
/// mid-download so the response body errors and the connection is aborted:
/// a response that just ended early would look complete to clients, which
/// then write truncated files.
struct VanishedChunk;

impl rocket::tokio::io::AsyncRead for VanishedChunk {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut rocket::tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "chunk vanished during download",
        )))
    }
}

#[derive(FromForm, Debug)]
struct ChunkIds<'a>(Vec<ChunkId<'a>>);

#[post(
    "/download",
    format = "application/x-www-form-urlencoded",
    data = "<chunk_ids>"
)]
async fn download_chunks(
    _user: EntitledUser,
    chunk_ids: Form<ChunkIds<'_>>,
) -> Result<MultipartStream<impl Stream<Item = MultipartSection<'_>>>, Status> {
    let cloned_chunk_ids: Vec<_> = chunk_ids
        .0
        .iter()
        .map(|chunk_id| (chunk_id.id().to_string(), chunk_id.file_path()))
        .collect();

    // A chunk can be gone, e.g. garbage-collected after the client listed a
    // record that has since been superseded and pruned by prune-versions.
    // Failing the whole batch makes the client retry, and its next list
    // returns the newer record.
    for (id, path) in &cloned_chunk_ids {
        if !fs::try_exists(path).await.unwrap_or(false) {
            warn!("download of missing chunk {:?}", id);
            return Err(Status::NotFound);
        }
    }

    Ok(MultipartStream::new_random(stream! {
        for (id, file_path) in cloned_chunk_ids {
            // Removed after the check above. Ending the response here would
            // look complete to the client, so fail the body instead: the
            // section below errors on read and the connection is aborted.
            match File::open(&file_path).await {
                Ok(file) => {
                    yield MultipartSection::new(file)
                        .add_header(ContentType::Text)
                        .add_header(Header::new("X-Chunk-ID", id));
                }
                Err(e) => {
                    error!("chunk {:?} vanished during download: {:?}", id, e);
                    yield MultipartSection::new(VanishedChunk)
                        .add_header(ContentType::Text)
                        .add_header(Header::new("X-Chunk-ID", id));
                    break;
                }
            }
        }
    }))
}

pub fn stage() -> AdHoc {
    AdHoc::on_ignite("Chunk Server Stage", |rocket| async {
        info!(
            "sync_entitlement_enforcement_mode={}",
            crate::auth::current_mode_name()
        );
        info!("sync_storage_quota_bytes={:?}", quota::limit());

        rocket.register("/", crate::catchers::catchers()).mount(
            "/chunks",
            routes![
                upload_chunks,
                retrieve,
                download_chunks
            ],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rocket::local::asynchronous::Client;
    use rocket::tokio::io::AsyncReadExt;

    #[rocket::async_test]
    async fn vanished_chunk_fails_to_read() {
        let mut buf = Vec::new();
        let err = VanishedChunk.read_to_end(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[get("/ok")]
    fn partial() -> MultipartStream<impl Stream<Item = MultipartSection<'static>>> {
        MultipartStream::new_random(stream! {
            yield MultipartSection::from_slice(b"good");
            yield MultipartSection::new(VanishedChunk);
        })
    }

    #[rocket::async_test]
    async fn multipart_body_errors_when_a_section_fails() {
        let client = Client::tracked(rocket::build().mount("/", routes![partial]))
            .await
            .unwrap();
        let mut response = client.get("/ok").dispatch().await;
        let mut body = Vec::new();
        let result = response.read_to_end(&mut body).await;
        assert!(result.is_err(), "body ended cleanly: {body:?}");
    }
}
