use multer::bytes::Bytes;
use multer::Multipart;
use rocket::data::{Data, Limits};
use rocket::fairing::AdHoc;
use rocket::response::content::RawText;

use rocket::async_stream::stream;

use rocket::futures::Stream;
use rocket::http::{ContentType, Header, Status};
use rocket::tokio::fs::File;
use rocket::tokio::time::timeout;

use crate::auth::EntitledUser;
use crate::chunk_id::ChunkId;
use crate::in_time::{InTime, BODY_TIMEOUT};
use crate::metadata::db::LazyDb;
use crate::{quota, storage};

mod request;
mod response;
mod store;

use crate::chunks::request::RawContentType;

/// Content is only stored under the id it hashes to, and a chunk that is stored
/// intact is never replaced (see `store`).
#[post("/upload", format = "multipart/form-data", data = "<upload>")]
async fn upload_chunks(
    user: EntitledUser,
    content_type: RawContentType<'_>,
    limits: &Limits,
    db: LazyDb<'_>,
    upload: Data<'_>,
) -> Result<(), Status> {
    let _slot = storage::upload_slot(user.id).await?;
    let boundary = multer::parse_boundary(content_type.0).map_err(|_| Status::BadRequest)?;
    let limit = limits.get("data-form").unwrap_or(Limits::DATA_FORM);
    let upload_stream = upload.open(limit);
    let mut multipart = Multipart::new(tokio_util::io::ReaderStream::new(upload_stream), boundary);

    let mut received = Vec::new();
    let outcome = timeout(BODY_TIMEOUT, receive(&mut multipart, &mut received))
        .await
        .unwrap_or(Err(Status::RequestTimeout));

    // What arrived whole is kept even if the rest did not. A first sync can
    // send more than fits in one request, and gets through because every
    // attempt leaves fewer chunks to send.
    store::store(user.id, &db, received).await?;
    outcome
}

/// Reads the chunks of an upload into `received`, until one is not readable.
async fn receive(
    multipart: &mut Multipart<'_>,
    received: &mut Vec<(String, Bytes)>,
) -> Result<(), Status> {
    while let Ok(Some(field)) = multipart.next_field().await {
        let Some(id) = field.name().and_then(ChunkId::parse) else {
            warn!("rejecting chunk upload with invalid chunk id");
            return Err(Status::BadRequest);
        };
        if id.is_empty() {
            continue;
        }
        let id = id.id().to_owned();

        let content = field.bytes().await.map_err(|e| {
            error!("Error reading chunk {:?}", e);
            Status::BadRequest
        })?;
        received.push((id, content));
    }
    Ok(())
}

/// Downloads one of the account's chunks
#[get("/<id>")]
async fn retrieve(
    user: EntitledUser,
    db: LazyDb<'_>,
    id: ChunkId<'_>,
) -> Result<RawText<File>, Status> {
    let stored = storage::open(user.id, &db).await?;
    let path = stored.readable(&id).ok_or(Status::NotFound)?;
    let file = File::open(path).await.map_err(|_| Status::NotFound)?;
    Ok(RawText(file))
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
async fn download_chunks<'r>(
    user: EntitledUser,
    db: LazyDb<'_>,
    chunk_ids: InTime<Form<ChunkIds<'r>>>,
) -> Result<MultipartStream<impl Stream<Item = MultipartSection<'r>>>, Status> {
    let ids: Vec<String> = chunk_ids.0 .0.iter().map(|c| c.id().to_owned()).collect();
    let stored = storage::open(user.id, &db).await?;

    // A chunk can be gone, e.g. garbage-collected after the client listed a
    // record that has since been superseded and pruned by prune-versions.
    // Failing the whole batch makes the client retry, and its next list
    // returns the newer record.
    let files = storage::blocking(move || {
        ids.into_iter()
            .map(|id| {
                let path = ChunkId::parse(&id).and_then(|c| stored.readable(&c));
                path.map(|path| (id.clone(), path)).ok_or(id)
            })
            .collect::<Result<Vec<_>, _>>()
    })
    .await?
    .map_err(|id| {
        warn!("download of missing chunk {:?}", id);
        Status::NotFound
    })?;

    Ok(MultipartStream::new_random(stream! {
        for (id, file_path) in files {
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
        info!("sync_user_folders={}", storage::moves_accounts());
        info!("sync_storage_quota_bytes={:?}", quota::chunk_limit());
        info!("sync_records_quota_bytes={:?}", quota::record_limit());

        rocket
            .register("/", crate::catchers::catchers())
            .mount("/chunks", routes![upload_chunks, retrieve, download_chunks])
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
