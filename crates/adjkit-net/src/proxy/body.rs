use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Instant;

use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};

use crate::capture::{
    CaptureSource, CapturedBody, ExchangeFailure, ObservedExchange, ObservedResponse,
};

/// An exchange that is not complete yet.
///
/// Its bodies hold references to it. It is published when the last one is gone, so exactly
/// once, whatever happens to the connections.
pub(super) struct PendingExchange {
    source: CaptureSource,
    started: Instant,
    /// Most bytes to keep of each body.
    max_body: usize,
    exchange: Mutex<Option<ObservedExchange>>,
}

impl PendingExchange {
    /// `exchange` needs a failure as its response, which stays if none arrives.
    pub(super) fn new(
        source: CaptureSource,
        exchange: ObservedExchange,
        max_body: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            started: Instant::now(),
            max_body,
            exchange: Mutex::new(Some(exchange)),
        })
    }

    pub(super) fn set_response(&self, response: Result<ObservedResponse, ExchangeFailure>) {
        if let Some(exchange) = self.lock().as_mut() {
            exchange.response = response;
        }
    }

    fn set_body(&self, side: Side, body: CapturedBody) {
        if let Some(exchange) = self.lock().as_mut() {
            match (side, &mut exchange.response) {
                (Side::Request, _) => exchange.request.body = body,
                (Side::Response, Ok(response)) => response.body = body,
                (Side::Response, Err(_)) => {}
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<ObservedExchange>> {
        self.exchange.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for PendingExchange {
    fn drop(&mut self) {
        let exchange = self.lock().take();
        if let Some(mut exchange) = exchange {
            let duration = self.started.elapsed().as_millis();
            exchange.duration_ms = u64::try_from(duration).unwrap_or(u64::MAX);
            self.source.publish(exchange);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Side {
    Request,
    Response,
}

/// Passes a body on unchanged and keeps a copy of its beginning.
pub(super) struct ObservedBody {
    inner: Incoming,
    copy: Option<BodyCopy>,
}

struct BodyCopy {
    exchange: Arc<PendingExchange>,
    side: Side,
    bytes: Vec<u8>,
    is_cut: bool,
    /// Whether the last frame was the end of the body. `None` while more can come.
    ended_well: Option<bool>,
}

impl ObservedBody {
    /// Does not copy anything when `exchange` is `None`.
    pub(super) fn new(
        inner: Incoming,
        exchange: Option<&Arc<PendingExchange>>,
        side: Side,
    ) -> Self {
        Self {
            inner,
            copy: exchange.map(|exchange| BodyCopy {
                exchange: Arc::clone(exchange),
                side,
                bytes: Vec::new(),
                is_cut: false,
                ended_well: None,
            }),
        }
    }
}

impl BodyCopy {
    fn add(&mut self, frame: Option<&Result<Frame<Bytes>, hyper::Error>>) {
        match frame {
            Some(Ok(frame)) => {
                let data = frame.data_ref().map_or(&[][..], |data| data);
                let room = self.exchange.max_body.saturating_sub(self.bytes.len());
                self.bytes.extend_from_slice(&data[..data.len().min(room)]);
                self.is_cut |= data.len() > room;
            }
            Some(Err(_)) => self.ended_well = Some(false),
            None => self.ended_well = Some(true),
        }
    }
}

impl Body for ObservedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(context));
        if let Some(copy) = &mut self.copy {
            copy.add(frame.as_ref());
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ObservedBody {
    fn drop(&mut self) {
        let Some(copy) = self.copy.take() else {
            return;
        };
        // A body of known length is often dropped after its last byte, without asking for more.
        let ended_well = copy
            .ended_well
            .unwrap_or_else(|| self.inner.is_end_stream());
        let body = if ended_well && !copy.is_cut {
            CapturedBody::complete(copy.bytes)
        } else {
            CapturedBody::truncated(copy.bytes)
        };
        copy.exchange.set_body(copy.side, body);
    }
}
