//! Tower middleware keeping the notifications about a document in order, and counting those that are
//! still being handled.
//!
//! Handlers run in parallel ([`Spawn`](super::Spawn)), so a change could overtake the opening of its
//! document or an earlier change to it, and a request the change sent right before it. The latter
//! is of no concern to most: an editor asks again. An agent changes files, asks once, and takes the
//! answer for what the files say now. Such requests wait on [`Changes`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use tokio::sync::{oneshot, watch};
use tower::Service;
use tower_lsp_server::jsonrpc::{Request, Response};
use tracing::warn;

/// The notifications about documents that are being handled.
#[derive(Debug, Default)]
pub struct Changes {
	count: watch::Sender<usize>,
	/// By document, what tells that the last one about it is done.
	last: Mutex<HashMap<String, oneshot::Receiver<()>>>,
}

impl Changes {
	/// Waits until the documents, and the index of those that were saved, are as the client last
	/// said: false if that takes too long for a request.
	pub async fn settled(&self) -> bool {
		const PATIENCE: Duration = Duration::from_secs(20);

		let mut count = self.count.subscribe();
		let settled = tokio::time::timeout(PATIENCE, count.wait_for(|&left| left == 0))
			.await
			.is_ok();
		if !settled {
			warn!("not waiting any longer for changes to be handled");
		}
		settled
	}

	/// Takes the place of `document` in the queue: with what tells that its turn has come.
	fn enter(self: &Arc<Self>, document: String) -> (Turn, Option<oneshot::Receiver<()>>) {
		let (done, last) = oneshot::channel();
		self.count.send_modify(|left| *left += 1);
		let before = (self.last.lock().unwrap_or_else(|err| err.into_inner())).insert(document, last);
		let turn = Turn {
			changes: Arc::clone(self),
			_done: done,
		};
		(turn, before)
	}
}

/// A notification that is being handled, until it is dropped: also by a panic.
struct Turn {
	changes: Arc<Changes>,
	_done: oneshot::Sender<()>,
}

impl Drop for Turn {
	fn drop(&mut self) {
		self.changes.count.send_modify(|left| *left -= 1);
	}
}

/// The document `req` tells about.
fn changed_document(req: &Request) -> Option<String> {
	let tells = matches!(
		req.method(),
		"textDocument/didOpen" | "textDocument/didChange" | "textDocument/didSave" | "textDocument/didClose"
	);
	let uri = req.params()?.get("textDocument")?.get("uri")?;
	tells.then(|| uri.as_str().map(str::to_string)).flatten()
}

/// Queues and counts notifications from the call itself, which is in the order they were sent.
pub struct InOrder<S> {
	pub inner: S,
	pub changes: Arc<Changes>,
}

impl<S> Service<Request> for InOrder<S>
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
		let Some(document) = changed_document(&req) else {
			return self.inner.call(req).boxed();
		};
		let (turn, before) = self.changes.enter(document);
		let future = self.inner.call(req);
		async move {
			let _turn = turn;
			if let Some(before) = before {
				// an error is what it ends in: nothing is sent
				_ = before.await;
			}
			future.await
		}
		.boxed()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Whatever each takes, those about a document are handled as they were sent, and all of them
	/// before one that waits.
	#[tokio::test(flavor = "multi_thread")]
	async fn in_order_by_document() {
		let handled = Arc::new(Mutex::new(vec![]));
		let changes = Arc::<Changes>::default();
		let log = Arc::clone(&handled);
		let mut service = InOrder {
			inner: tower::service_fn(move |req: Request| {
				let log = Arc::clone(&log);
				async move {
					let params = req.params().unwrap();
					let version = params["textDocument"]["version"].as_u64().unwrap();
					tokio::time::sleep(Duration::from_millis(20 - 2 * version)).await;
					assert_ne!(version, 3, "a handler that panics is no reason to stop");
					log.lock()
						.unwrap()
						.push((params["textDocument"]["uri"].to_string(), version));
					Ok::<_, ()>(None)
				}
			}),
			changes: Arc::clone(&changes),
		};
		for version in 0..10 {
			for uri in ["a", "b"] {
				let params = serde_json::json!({"textDocument": {"uri": uri, "version": version}});
				let req = Request::build("textDocument/didChange").params(params).finish();
				tokio::spawn(service.call(req));
			}
		}
		assert!(changes.settled().await);
		let handled = handled.lock().unwrap();
		for uri in ["\"a\"", "\"b\""] {
			let versions = (handled.iter().filter(|(of, _)| of == uri)).map(|(_, version)| *version);
			assert_eq!(versions.collect::<Vec<_>>(), [0, 1, 2, 4, 5, 6, 7, 8, 9]);
		}
	}
}
