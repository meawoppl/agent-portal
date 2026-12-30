//! Outbound budgets include the frame currently being written, not just the
//! queue. A receiver releases its previous permits only on the next receive.
use axum::extract::ws::Utf8Bytes;
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

const CONNECTION_BYTES: usize = 64 * 1024 * 1024;
const PROCESS_BYTES: usize = 256 * 1024 * 1024;

pub trait OutboundMessage {
    fn outbound_bytes(&self) -> Result<usize, ()>;
}

struct Counter(usize);
impl std::io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
macro_rules! json_weight {
    ($($ty:ty),*) => { $(impl OutboundMessage for $ty {
        fn outbound_bytes(&self) -> Result<usize, ()> {
            let mut counter = Counter(0);
            serde_json::to_writer(&mut counter, self).map_err(|_| ())?;
            Ok(counter.0.max(1))
        }
    })* };
}
json_weight!(
    shared::ServerToProxy,
    shared::ServerToClient,
    shared::ServerToLauncher
);
impl OutboundMessage for shared::TunnelFrame {
    fn outbound_bytes(&self) -> Result<usize, ()> {
        use ws_bridge::WsCodec;
        match self.encode().map_err(|_| ())? {
            ws_bridge::WsMessage::Text(bytes) => Ok(bytes.len().max(1)),
            ws_bridge::WsMessage::Binary(bytes) => Ok(bytes.len().max(1)),
        }
    }
}

type Permits = (OwnedSemaphorePermit, OwnedSemaphorePermit);
pub(crate) enum Delivery<T> {
    Owned(T),
    Shared { value: Arc<T>, json: Utf8Bytes },
}

impl<T: Clone> Delivery<T> {
    fn into_owned(self) -> T {
        match self {
            Self::Owned(value) => value,
            Self::Shared { value, .. } => Arc::unwrap_or_clone(value),
        }
    }
}

struct Queued<T> {
    value: Delivery<T>,
    permits: Permits,
}

/// Count, per-connection byte, and process-wide byte bounded sender.
/// Overflow cancels the entire connection so both socket halves are reclaimed.
pub struct ConnSender<T> {
    tx: mpsc::Sender<Queued<T>>,
    bytes: Arc<Semaphore>,
    process: Arc<Semaphore>,
    cancel: CancellationToken,
    close_reason: Arc<OnceLock<&'static str>>,
}
impl<T> Clone for ConnSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            bytes: self.bytes.clone(),
            process: self.process.clone(),
            cancel: self.cancel.clone(),
            close_reason: self.close_reason.clone(),
        }
    }
}
impl<T> ConnSender<T> {
    /// Stop both socket halves when a failed durable operation requires replay.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub(crate) fn close_with_reason(&self, reason: &'static str) {
        self.set_close_reason(reason);
        self.cancel.cancel();
    }
    pub(crate) fn set_close_reason(&self, reason: &'static str) {
        let _ = self.close_reason.set(reason);
    }
    pub(crate) fn close_reason(&self) -> Arc<OnceLock<&'static str>> {
        self.close_reason.clone()
    }
    pub fn same_channel(&self, other: &Self) -> bool {
        self.tx.same_channel(&other.tx)
    }
}
impl<T: OutboundMessage> ConnSender<T> {
    pub fn send(&self, value: T) -> Result<(), mpsc::error::SendError<T>> {
        if self.cancel.is_cancelled() {
            return Err(mpsc::error::SendError(value));
        }
        let size = value.outbound_bytes().ok();
        self.enqueue(Delivery::Owned(value), size)
            .map_err(|value| match value {
                Delivery::Owned(value) => mpsc::error::SendError(value),
                Delivery::Shared { .. } => unreachable!(),
            })
    }

    /// File streams may be larger than the connection's queue budget. Pace
    /// their producer while keeping the same byte accounting as live traffic.
    pub(crate) async fn send_paced(&self, value: T) -> Result<(), ()> {
        let size = u32::try_from(value.outbound_bytes()?).map_err(|_| ())?;
        tokio::select! {
            _ = self.cancel.cancelled() => Err(()),
            _ = self.tx.closed() => Err(()),
            result = async {
                let permits = (
                    self.bytes.clone().acquire_many_owned(size).await.map_err(|_| ())?,
                    self.process.clone().acquire_many_owned(size).await.map_err(|_| ())?,
                );
                self.tx.send(Queued {value: Delivery::Owned(value), permits}).await.map_err(|_| ())
            } => result
        }
    }

    pub(crate) fn send_shared(&self, value: Arc<T>, json: Utf8Bytes) -> Result<(), ()> {
        // Count each outstanding delivery even when the backing bytes are
        // shared. Many stalled viewers can all require redacted copies later.
        let size = json.len();
        self.enqueue(Delivery::Shared { value, json }, Some(size))
            .map_err(|_| ())
    }

    fn enqueue(&self, value: Delivery<T>, size: Option<usize>) -> Result<(), Delivery<T>> {
        if self.cancel.is_cancelled() {
            return Err(value);
        }
        let permits = size.and_then(|bytes| {
            let bytes = u32::try_from(bytes).ok()?;
            Some((
                self.bytes.clone().try_acquire_many_owned(bytes).ok()?,
                self.process.clone().try_acquire_many_owned(bytes).ok()?,
            ))
        });
        let Some(permits) = permits else {
            self.close_with_reason("outbound_overflow");
            return Err(value);
        };
        self.tx
            .try_send(Queued { value, permits })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(queued) => {
                    self.close_with_reason("outbound_overflow");
                    queued.value
                }
                mpsc::error::TrySendError::Closed(queued) => queued.value,
            })
    }
}

pub struct ConnReceiver<T> {
    rx: mpsc::Receiver<Queued<T>>,
    in_flight: Option<Permits>,
    cancel: CancellationToken,
}
impl<T> ConnReceiver<T> {
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
    pub async fn recv(&mut self) -> Option<T>
    where
        T: Clone,
    {
        self.recv_delivery().await.map(Delivery::into_owned)
    }
    pub(crate) async fn recv_delivery(&mut self) -> Option<Delivery<T>> {
        self.in_flight = None;
        let Queued { value, permits } = self.rx.recv().await?;
        self.in_flight = Some(permits);
        Some(value)
    }
    pub(crate) fn poll_delivery(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Delivery<T>>> {
        self.in_flight = None;
        self.rx.poll_recv(cx).map(|queued| {
            queued.map(|Queued { value, permits }| {
                self.in_flight = Some(permits);
                value
            })
        })
    }
    pub fn try_recv(&mut self) -> Result<T, mpsc::error::TryRecvError>
    where
        T: Clone,
    {
        self.in_flight = None;
        let Queued { value, permits } = self.rx.try_recv()?;
        self.in_flight = Some(permits);
        Ok(value.into_owned())
    }
}

pub fn conn_channel<T>(capacity: usize) -> (ConnSender<T>, ConnReceiver<T>) {
    static PROCESS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    channel_with_budget(
        capacity,
        CONNECTION_BYTES,
        PROCESS
            .get_or_init(|| Arc::new(Semaphore::new(PROCESS_BYTES)))
            .clone(),
    )
}
fn channel_with_budget<T>(
    capacity: usize,
    limit: usize,
    process: Arc<Semaphore>,
) -> (ConnSender<T>, ConnReceiver<T>) {
    let (tx, rx) = mpsc::channel(capacity);
    let cancel = CancellationToken::new();
    (
        ConnSender {
            tx,
            bytes: Arc::new(Semaphore::new(limit)),
            process,
            cancel: cancel.clone(),
            close_reason: Arc::new(OnceLock::new()),
        },
        ConnReceiver {
            rx,
            in_flight: None,
            cancel,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Clone, Debug)]
    struct Frame(usize);
    impl OutboundMessage for Frame {
        fn outbound_bytes(&self) -> Result<usize, ()> {
            Ok(self.0)
        }
    }
    #[test]
    fn bytes_include_in_flight_and_release_on_drop() {
        let process = Arc::new(Semaphore::new(10));
        let (tx, mut rx) = channel_with_budget(100, 8, process.clone());
        tx.send(Frame(6)).unwrap();
        rx.try_recv().unwrap();
        assert_eq!(process.available_permits(), 4);
        assert!(tx.send(Frame(3)).is_err());
        assert!(rx.cancellation_token().is_cancelled());
        drop(rx);
        assert_eq!(process.available_permits(), 10);
    }
    #[test]
    fn full_queue_cancels_even_when_the_socket_keeps_a_sender() {
        let (tx, rx) = conn_channel(1);
        let retained_sender = tx.clone();
        tx.send(Frame(1)).unwrap();
        assert!(tx.send(Frame(1)).is_err());
        assert!(rx.cancellation_token().is_cancelled());
        assert!(retained_sender.send(Frame(1)).is_err());
    }

    #[test]
    fn process_budget_is_shared_across_connections() {
        let process = Arc::new(Semaphore::new(10));
        let (a, rx_a) = channel_with_budget(2, 10, process.clone());
        let (b, _rx_b) = channel_with_budget(2, 10, process.clone());
        a.send(Frame(7)).unwrap();
        assert!(b.send(Frame(4)).is_err());
        drop(rx_a);
        let (c, _rx_c) = channel_with_budget(2, 10, process.clone());
        c.send(Frame(4)).unwrap();
        assert_eq!(process.available_permits(), 6);
    }
}
