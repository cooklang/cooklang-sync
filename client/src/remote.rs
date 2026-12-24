use futures::{Stream, StreamExt};
use path_slash::PathExt as _;
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

use log::trace;

use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};
use reqwest::{Client, StatusCode};

use crate::errors::SyncError;

/// User-Agent sent on every request, e.g. "cooklang-sync-client/0.4.11".
/// Lets the server identify the client version in logs when diagnosing
/// misbehaving clients.
const CLIENT_USER_AGENT: &str = concat!("cooklang-sync-client/", env!("CARGO_PKG_VERSION"));
/// Duplicates the version from User-Agent into a dedicated header so log
/// pipelines can extract the client version without parsing User-Agent.
const CLIENT_VERSION_HEADER: &str = "x-client-version";
type Result<T, E = SyncError> = std::result::Result<T, E>;

pub const REQUEST_TIMEOUT_SECS: u64 = 60;
/// A chunk download carries file content, so how long it takes depends on
/// the connection, not on the server. It gets a limit of its own: long enough
/// for one batch on a slow mobile link, still finite so a dead connection is
/// noticed.
pub const DOWNLOAD_TIMEOUT_SECS: u64 = 300;

#[derive(Deserialize, Serialize, Debug)]
pub struct ResponseFileRecord {
    pub id: i32,
    pub path: String,
    pub deleted: bool,
    pub chunk_ids: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum CommitResultStatus {
    Success(i32),
    NeedChunks(String),
    /// The account has reached its storage limit. Not in the response body:
    /// the server answers with a status.
    #[serde(skip)]
    StorageFull,
}

pub struct Remote {
    api_endpoint: String,
    token: String,
    uuid: String,
    client: Client,
}

impl Remote {
    pub fn new(api_endpoint: &str, token: &str) -> Remote {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(USER_AGENT, HeaderValue::from_static(CLIENT_USER_AGENT));
        default_headers.insert(
            CLIENT_VERSION_HEADER,
            HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
        );

        let client = Client::builder()
            .gzip(true)
            .timeout(std::time::Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .default_headers(default_headers)
            .build()
            .unwrap();

        Self {
            api_endpoint: api_endpoint.into(),
            uuid: Uuid::new_v4().into(),
            token: token.into(),
            client,
        }
    }
}
impl Remote {
    fn auth_headers(&self) -> HeaderMap {
        let auth_value = format!("Bearer {}", self.token);

        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(&auth_value).unwrap());

        headers
    }

    pub async fn upload(&self, chunk: &str, content: Vec<u8>) -> Result<()> {
        trace!("uploading chunk {:?}", chunk);

        let response = self
            .client
            .post(self.api_endpoint.clone() + "/chunks/" + chunk)
            .headers(self.auth_headers())
            .body(content)
            .send()
            .await?;

        match response.status() {
            StatusCode::OK => Ok(()),
            StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized),
            StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired),
            status => Err(SyncError::Unknown(format!(
                "Upload chunk failed with status: {}",
                status
            ))),
        }
    }

    /// Uploads chunks. Returns false if the server refuses them because the
    /// account has reached its storage limit.
    pub async fn upload_batch(&self, chunks: Vec<(String, Vec<u8>)>) -> Result<bool> {
        trace!(
            "uploading chunks {:?}",
            chunks.iter().map(|(c, _)| c).collect::<Vec<_>>()
        );

        // Generate a random boundary string
        let boundary = format!("------------------------{}", Uuid::new_v4());
        let mut headers = self.auth_headers();
        headers.insert(
            "content-type",
            HeaderValue::from_str(&format!("multipart/form-data; boundary={}", &boundary)).unwrap(),
        );

        let final_boundary = format!("--{}--\r\n", &boundary).into_bytes();

        // Create a stream of chunk data
        let stream = futures::stream::iter(chunks)
            .map(move |(chunk_id, content)| {
                let part = format!(
                    "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"{chunk_id}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n",
                    boundary = &boundary,
                    chunk_id = chunk_id
                );

                let end = "\r\n".to_string();

                // Combine part header, content, and end into a single stream
                futures::stream::iter(vec![
                    Ok::<_, SyncError>(part.into_bytes()),
                    Ok::<_, SyncError>(content),
                    Ok::<_, SyncError>(end.into_bytes()),
                ])
            })
            .flatten();

        // Add final boundary

        let stream = stream.chain(futures::stream::once(async move { Ok(final_boundary) }));

        let response = self
            .client
            .post(self.api_endpoint.clone() + "/chunks/upload")
            .headers(headers)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await?;

        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::INSUFFICIENT_STORAGE => Ok(false),
            StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized),
            StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired),
            status => Err(SyncError::Unknown(format!(
                "Upload batch failed with status: {}",
                status
            ))),
        }
    }

    pub async fn download(&self, chunk: &str) -> Result<Vec<u8>> {
        trace!("downloading chunk {:?}", chunk);

        let response = self
            .client
            .get(self.api_endpoint.clone() + "/chunks/" + chunk)
            .headers(self.auth_headers())
            .send()
            .await?;

        match response.status() {
            StatusCode::OK => match response.bytes().await {
                Ok(bytes) => Ok(bytes.to_vec()),
                Err(_) => Err(SyncError::BodyExtractError),
            },
            StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized),
            StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired),
            status => Err(SyncError::Unknown(format!(
                "Download chunk failed with status: {}",
                status
            ))),
        }
    }

    pub async fn list(&self, local_jid: i32) -> Result<Vec<ResponseFileRecord>> {
        trace!("list after {:?}", local_jid);

        let jid_string = local_jid.to_string();

        let response = self
            .client
            .get(self.api_endpoint.clone() + "/metadata/list?jid=" + &jid_string)
            .headers(self.auth_headers())
            .send()
            .await?;

        match response.status() {
            StatusCode::OK => {
                let records = response.json::<Vec<ResponseFileRecord>>().await?;

                Ok(records)
            }
            StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized),
            StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired),
            status => Err(SyncError::Unknown(format!(
                "List metadata failed with status: {}",
                status
            ))),
        }
    }

    pub async fn poll(&self) -> Result<()> {
        trace!("started poll");

        // setting its larger than the request timeout to avoid timeouts from the server
        let seconds = REQUEST_TIMEOUT_SECS + 10;

        let seconds_string = seconds.to_string();

        let response = self
            .client
            .get(
                self.api_endpoint.clone()
                    + "/metadata/poll?seconds="
                    + &seconds_string
                    + "&uuid="
                    + &self.uuid,
            )
            .headers(self.auth_headers())
            .send()
            .await;

        // Handle the response, ignoring timeout errors
        match response {
            Ok(response) => match response.status() {
                StatusCode::OK => Ok(()),
                StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized),
                StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired),
                status => Err(SyncError::Unknown(format!(
                    "Poll metadata failed with status: {}",
                    status
                ))),
            },
            Err(e) if e.is_timeout() => Ok(()), // Ignore timeout errors
            Err(e) => Err(e.into()),
        }
    }

    pub async fn commit(
        &self,
        path: &str,
        deleted: bool,
        chunk_ids: &str,
    ) -> Result<CommitResultStatus> {
        trace!("commit {:?}", path);

        let path = Path::new(path);

        let params = [
            ("deleted", if deleted { "true" } else { "false" }),
            ("chunk_ids", chunk_ids),
            ("path", &path.to_slash().unwrap()),
        ];

        let response = self
            .client
            .post(self.api_endpoint.clone() + "/metadata/commit" + "?uuid=" + &self.uuid)
            .headers(self.auth_headers())
            .form(&params)
            .send()
            .await?;

        match response.status() {
            StatusCode::OK => {
                let records = response.json::<CommitResultStatus>().await?;

                Ok(records)
            }
            StatusCode::INSUFFICIENT_STORAGE => Ok(CommitResultStatus::StorageFull),
            StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized),
            StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired),
            status => Err(SyncError::Unknown(format!(
                "Commit metadata failed with status: {}",
                status
            ))),
        }
    }

    pub async fn download_batch<'a>(
        &'a self,
        chunk_ids: Vec<&'a str>,
    ) -> impl Stream<Item = Result<(String, Vec<u8>)>> + Unpin + 'a {
        Box::pin(async_stream::try_stream! {
            trace!("Starting download_batch with chunk_ids: {:?}", chunk_ids);

            let params: Vec<(&str, &str)> = chunk_ids.iter().map(|&id| ("chunk_ids[]", id)).collect();

            let response = self
                .client
                .post(self.api_endpoint.clone() + "/chunks/download")
                .headers(self.auth_headers())
                .timeout(std::time::Duration::from_secs(DOWNLOAD_TIMEOUT_SECS))
                .form(&params)
                .send()
                .await?;
            trace!("Received response with status: {:?}", response.status());

            match response.status() {
                StatusCode::OK => {
                    let content_type = response
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .ok_or(SyncError::BatchDownloadError(
                            "No content-type header".to_string(),
                        ))?
                        .to_string();

                    let boundary = content_type
                        .split("boundary=")
                        .nth(1)
                        .ok_or(SyncError::BatchDownloadError(
                            "No boundary in content-type header".to_string(),
                        ))?;

                    let boundary_bytes = format!("--{}", boundary).into_bytes();

                    let mut stream = response.bytes_stream();
                    let mut parser = MultipartParser::new(boundary_bytes);

                    while let Some(chunk) = stream.next().await {
                        parser.push(&chunk?);

                        // Process complete parts from buffer
                        while let Some((chunk_id, content)) = parser.next_part()? {
                            yield (chunk_id, content);
                        }
                    }
                }
                StatusCode::UNAUTHORIZED => Err(SyncError::Unauthorized)?,
                StatusCode::PAYMENT_REQUIRED => Err(SyncError::PaymentRequired)?,
                status => Err(SyncError::Unknown(format!("Download batch failed with status: {}", status)))?,
            }
        })
    }
}

/// Cuts a multipart response into its parts as the bytes arrive.
///
/// The response for one batch can be megabytes long and arrives in reads of a
/// few kilobytes, so the parser remembers how far it has already looked for
/// the next boundary: every byte is searched once, however many reads a part
/// is spread over.
struct MultipartParser {
    boundary: Vec<u8>,
    buffer: Vec<u8>,
    /// How much of `buffer` is known not to contain the start of the
    /// boundary that ends the current part.
    searched: usize,
}

impl MultipartParser {
    fn new(boundary: Vec<u8>) -> Self {
        Self {
            boundary,
            buffer: Vec::new(),
            searched: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// The next complete part, or `None` when more data is needed.
    fn next_part(&mut self) -> Result<Option<(String, Vec<u8>)>> {
        let boundary_len = self.boundary.len();

        loop {
            // A part starts right after a boundary: drop whatever precedes
            // the first one.
            if !self.buffer.starts_with(&self.boundary) {
                match find_boundary(&self.buffer, &self.boundary) {
                    Some(start) => {
                        self.buffer.drain(..start);
                        self.searched = 0;
                    }
                    None => return Ok(None),
                }
            }

            let from = self.searched.max(boundary_len);
            if self.buffer.len() < from {
                return Ok(None);
            }

            match find_boundary(&self.buffer[from..], &self.boundary) {
                Some(offset) => {
                    let end = from + offset;
                    let part = process_part(&self.buffer[boundary_len..end])?;
                    self.buffer.drain(..end);
                    self.searched = 0;

                    if part.is_some() {
                        return Ok(part);
                    }
                }
                None => {
                    // The boundary may be cut in half by the end of the
                    // buffer: look at its last bytes again next time.
                    self.searched = (self.buffer.len() + 1).saturating_sub(boundary_len);
                    return Ok(None);
                }
            }
        }
    }
}

// Helper function to process a single part
fn process_part(part: &[u8]) -> Result<Option<(String, Vec<u8>)>> {
    if let Some(headers_end) = find_double_crlf(part) {
        let headers = std::str::from_utf8(&part[..headers_end])
            .map_err(|_| SyncError::BatchDownloadError("Invalid headers".to_string()))?;

        let chunk_id = headers
            .lines()
            .find(|line| line.starts_with("X-Chunk-ID:"))
            .and_then(|line| line.split(": ").nth(1))
            .ok_or(SyncError::BatchDownloadError(
                "No chunk ID found".to_string(),
            ))?
            .trim()
            .to_string();

        // remove last 2 bytes as they are the boundary
        let content = part[headers_end + 4..part.len() - 2].to_vec();
        Ok(Some((chunk_id, content)))
    } else {
        Ok(None)
    }
}

// Helper function to find boundary in buffer
fn find_boundary(data: &[u8], boundary: &[u8]) -> Option<usize> {
    memchr::memmem::find(data, boundary)
}

// Helper function to find double CRLF
fn find_double_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|window| window == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDARY: &[u8] = b"--bound";

    fn body(parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, content) in parts {
            body.extend_from_slice(BOUNDARY);
            body.extend_from_slice(format!("\r\nX-Chunk-ID: {id}\r\nContent-Type: text/plain\r\n\r\n").as_bytes());
            body.extend_from_slice(content);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(BOUNDARY);
        body.extend_from_slice(b"--\r\n");
        body
    }

    /// Feeds `body` to a parser `step` bytes at a time and collects the parts.
    fn parse(body: &[u8], step: usize) -> Vec<(String, Vec<u8>)> {
        let mut parser = MultipartParser::new(BOUNDARY.to_vec());
        let mut parts = Vec::new();
        for piece in body.chunks(step) {
            parser.push(piece);
            while let Some(part) = parser.next_part().expect("well-formed body") {
                parts.push(part);
            }
        }
        parts
    }

    #[test]
    fn multipart_parser_yields_each_part_whatever_the_read_size() {
        let binary: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let parts: Vec<(&str, &[u8])> = vec![
            ("c1", b"Eggs\n"),
            ("c2", b""),
            ("c3", b"two\r\n\r\nblank lines and a -- dash --boun lookalike"),
            ("c4", &binary),
        ];
        let body = body(&parts);

        // Read sizes from one byte to the whole body: a boundary gets cut at
        // every possible place.
        for step in [1, 2, 3, 7, 8, 64, 4096, body.len()] {
            let parsed = parse(&body, step);
            let expected: Vec<(String, Vec<u8>)> =
                parts.iter().map(|(id, c)| (id.to_string(), c.to_vec())).collect();
            assert_eq!(parsed, expected, "read size {step}");
        }
    }

    #[test]
    fn multipart_parser_waits_for_the_closing_boundary() {
        let mut parser = MultipartParser::new(BOUNDARY.to_vec());
        parser.push(b"--bound\r\nX-Chunk-ID: c1\r\n\r\nEggs\n\r\n--bou");
        assert!(parser.next_part().unwrap().is_none(), "the part is not closed yet");
        parser.push(b"nd--\r\n");
        assert_eq!(parser.next_part().unwrap(), Some(("c1".to_string(), b"Eggs\n".to_vec())));
        assert!(parser.next_part().unwrap().is_none());
    }

    #[test]
    fn multipart_parser_reports_a_part_without_a_chunk_id() {
        let mut parser = MultipartParser::new(BOUNDARY.to_vec());
        parser.push(b"--bound\r\nContent-Type: text/plain\r\n\r\nEggs\n\r\n--bound--\r\n");
        assert!(matches!(parser.next_part(), Err(SyncError::BatchDownloadError(_))));
    }
}
