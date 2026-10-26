//! Tower middleware bounding how long a client waits for an answer.
//!
//! `tower::timeout::Timeout` fails the call, and `tower-lsp-server` answers a failed call with
//! nothing at all: the client then waits for a response that never comes. [`Deadline`] answers
//! requests that run out of time with an error instead. The handler itself keeps running when
//! the inner service is [`Spawn`](super::Spawn): dropping its join handle only detaches it.

use std::task::{Context, Poll};
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use tower::Service;
use tower_lsp_server::jsonrpc::{Error, ErrorCode, Request, Response};
use tracing::warn;

/// `ServerCancelled` of LSP 3.17: the server gave up on the request, the client may retry it.
const SERVER_CANCELLED: i64 = -32802;

pub struct Deadline<S> {
	pub inner: S,
	pub after: Duration,
}

impl<S> Service<Request> for Deadline<S>
where
	S: Service<Request, Response = Option<Response>>,
	S::Future: Send + 'static,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = BoxFuture<'static, Result<Option<Response>, S::Error>>;

	#[inline]
	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Request) -> Self::Future {
		let id = req.id().cloned();
		let method = req.method().to_string();
		let after = self.after;
		let future = self.inner.call(req);
		async move {
			match tokio::time::timeout(after, future).await {
				Ok(result) => result,
				Err(_) => {
					warn!("{method} took longer than {after:?}, giving up on it");
					// notifications have nobody to answer
					Ok(id.map(|id| {
						Response::from_error(
							id,
							Error {
								code: ErrorCode::ServerError(SERVER_CANCELLED),
								message: format!("{method} took longer than {}s", after.as_secs()).into(),
								data: None,
							},
						)
					}))
				}
			}
		}
		.boxed()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tower::ServiceExt;

	fn slow() -> impl Service<Request, Response = Option<Response>, Error = (), Future: Send + 'static> {
		tower::service_fn(|_: Request| async {
			tokio::time::sleep(Duration::from_secs(2)).await;
			Ok::<_, ()>(None)
		})
	}

	#[tokio::test]
	async fn answers_requests_out_of_time() {
		let deadline = Deadline {
			inner: slow(),
			after: Duration::from_millis(20),
		};
		let request = Request::build("textDocument/references").id(7).finish();
		let response = deadline.oneshot(request).await.unwrap().expect("no response");
		let (id, result) = response.into_parts();
		assert_eq!(id, tower_lsp_server::jsonrpc::Id::Number(7));
		assert_eq!(result.unwrap_err().code, ErrorCode::ServerError(SERVER_CANCELLED));
	}

	#[tokio::test]
	async fn notifications_get_no_answer() {
		let deadline = Deadline {
			inner: slow(),
			after: Duration::from_millis(20),
		};
		let notification = Request::build("textDocument/didOpen").finish();
		assert!(deadline.oneshot(notification).await.unwrap().is_none());
	}
}
