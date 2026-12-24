use std::time::Duration;

use rocket::data::{Data, FromData, Outcome};
use rocket::http::Status;
use rocket::request::Request;
use rocket::tokio::time::timeout;

/// How long a request body may take to arrive. Released clients give up on a
/// commit or an upload after 60 seconds.
pub(crate) const BODY_TIMEOUT: Duration = Duration::from_secs(120);

/// A request body that arrived within [`BODY_TIMEOUT`]. Without a limit,
/// requests that send a byte now and then pile up in memory.
pub(crate) struct InTime<T>(pub(crate) T);

#[rocket::async_trait]
impl<'r, T: FromData<'r>> FromData<'r> for InTime<T> {
    /// `None` if the time was up.
    type Error = Option<T::Error>;

    async fn from_data(req: &'r Request<'_>, data: Data<'r>) -> Outcome<'r, Self> {
        match timeout(BODY_TIMEOUT, T::from_data(req, data)).await {
            Ok(Outcome::Success(body)) => Outcome::Success(InTime(body)),
            Ok(Outcome::Error((status, e))) => Outcome::Error((status, Some(e))),
            Ok(Outcome::Forward(forward)) => Outcome::Forward(forward),
            Err(_) => Outcome::Error((Status::RequestTimeout, None)),
        }
    }
}
