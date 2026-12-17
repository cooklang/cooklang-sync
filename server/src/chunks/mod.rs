use multer::Multipart;
use rocket::data::{Data, Limits};
use rocket::fairing::AdHoc;
use rocket::response::content::RawText;
use rocket::tokio::fs::{self, create_dir_all};
use rocket::tokio::io::AsyncWriteExt;

use rocket::async_stream::stream;

use rocket::futures::Stream;
use rocket::http::{ContentType, Header, Status};
use rocket::tokio::fs::File;

use crate::auth::EntitledUser;
use crate::chunk_id::ChunkId;

mod request;
mod response;

use crate::chunks::request::RawContentType;

fn io_error(e: std::io::Error) -> Status {
    error!("chunk storage error: {:?}", e);
    Status::InternalServerError
}

#[post("/", format = "multipart/form-data", data = "<upload>")]
async fn upload_chunks_deprecated(
    _user: EntitledUser,
    content_type: RawContentType<'_>,
    limits: &Limits,
    upload: Data<'_>,
) -> Result<(), Status> {
    let boundary = multer::parse_boundary(content_type.0).unwrap();
    let upload_stream = upload.open(limits.get("data-form").unwrap());
    let mut multipart = Multipart::new(tokio_util::io::ReaderStream::new(upload_stream), boundary);

    while let Ok(Some(mut field)) = multipart.next_field().await {
        // The field name is client-controlled and is used to build a path on
        // disk, so it must be validated before use.
        let chunk_id = match field.name().and_then(ChunkId::parse) {
            Some(id) => id,
            None => {
                warn!("rejecting chunk upload with invalid chunk id");
                return Err(Status::BadRequest);
            }
        };

        if chunk_id.is_empty() {
            continue;
        }

        let full_path = chunk_id.file_path();

        if let Some(parent) = full_path.parent() {
            create_dir_all(parent).await.map_err(io_error)?;
        }

        let mut file = File::create(full_path.clone()).await.map_err(io_error)?;

        while let Some(chunk) = match field.chunk().await {
            Ok(v) => v,
            Err(_e) => {
                fs::remove_file(&full_path).await.ok();

                // TODO
                panic!("Error reading chunk");
            }
        } {
            let _ = file.write_all(&chunk).await.map_err(|_| {
                std::fs::remove_file(&full_path).ok();
            });
        }
    }

    Ok(())
}

#[post("/upload", format = "multipart/form-data", data = "<upload>")]
async fn upload_chunks(
    _user: EntitledUser,
    content_type: RawContentType<'_>,
    limits: &Limits,
    upload: Data<'_>,
) -> Result<(), Status> {
    let boundary = multer::parse_boundary(content_type.0).unwrap();
    let upload_stream = upload.open(limits.get("data-form").unwrap());
    let mut multipart = Multipart::new(tokio_util::io::ReaderStream::new(upload_stream), boundary);

    while let Ok(Some(mut field)) = multipart.next_field().await {
        // The field name is client-controlled and is used to build a path on
        // disk, so it must be validated before use.
        let chunk_id = match field.name().and_then(ChunkId::parse) {
            Some(id) => id,
            None => {
                warn!("rejecting chunk upload with invalid chunk id");
                return Err(Status::BadRequest);
            }
        };

        if chunk_id.is_empty() {
            continue;
        }

        let full_path = chunk_id.file_path();

        if let Some(parent) = full_path.parent() {
            create_dir_all(parent).await.map_err(io_error)?;
        }

        let mut file = File::create(full_path.clone()).await.map_err(io_error)?;

        while let Some(chunk) = match field.chunk().await {
            Ok(v) => v,
            Err(e) => {
                error!("Error reading chunk {:?}", e);
                fs::remove_file(&full_path).await.ok();

                // TODO
                panic!("Error reading chunk");
            }
        } {
            let _ = file.write_all(&chunk).await.map_err(|_| {
                std::fs::remove_file(&full_path).ok();
            });
        }
    }

    Ok(())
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

        rocket.register("/", crate::catchers::catchers()).mount(
            "/chunks",
            routes![
                upload_chunks,
                upload_chunks_deprecated,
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
