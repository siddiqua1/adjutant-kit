//! Observed exchanges, and the bus that carries them from many producers to one consumer.

mod body;
mod bus;
mod exchange;

pub use body::{BodyError, CapturedBody, MAX_DECODED_BODY};
pub use bus::{
    BusHealth, BusLimits, CaptureBus, CaptureEnvelope, CaptureEvent, CaptureLoss, CaptureReceiver,
    CaptureSource, FlowCounters, SourceHealth,
};
pub(crate) use exchange::is_transfer_header;
pub use exchange::{ExchangeFailure, Headers, ObservedExchange, ObservedRequest, ObservedResponse};
