//! Prioritised, single-writer stdout channel.
//!
//! All `HostMsg` frames funnel through one writer thread so frames are never
//! interleaved. Two queues are used: a *control* queue (handshake, pongs,
//! terminal diffs, telemetry) that is always drained first, and a bounded
//! *bulk* queue for file chunks. This keeps RTT probes and typing latency
//! flat even while a large download saturates the link, and the bounded queue
//! applies natural back-pressure to file readers.

use std::io::{BufWriter, Write};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, select, unbounded};
use pane_proto::{HostMsg, write_frame};

/// Number of 64 KiB chunks that may be queued before readers block (~2 MiB).
const BULK_QUEUE_DEPTH: usize = 32;

#[derive(Clone)]
pub struct Outbox {
    control: Sender<HostMsg>,
    bulk: Sender<HostMsg>,
    desktop_notify: Sender<()>,
    desktop_slot: Arc<Mutex<Option<HostMsg>>>,
    handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl Outbox {
    pub fn spawn<W: Write + Send + 'static>(sink: W) -> Self {
        let (control, control_rx) = unbounded();
        let (bulk, bulk_rx) = bounded(BULK_QUEUE_DEPTH);
        let (desktop_notify, desktop_rx) = bounded(1);
        let desktop_slot = Arc::new(Mutex::new(None));
        let slot_bg = Arc::clone(&desktop_slot);
        let handle = std::thread::Builder::new()
            .name("stdout-writer".into())
            .spawn(move || writer_loop(sink, control_rx, bulk_rx, desktop_rx, slot_bg))
            .expect("spawn writer thread");
        Self {
            control,
            bulk,
            desktop_notify,
            desktop_slot,
            handle: Arc::new(Mutex::new(Some(handle))),
        }
    }

    /// Queue a latency-sensitive message.
    pub fn send(&self, msg: HostMsg) {
        let _ = self.control.send(msg);
    }

    /// Queue a bulk message, blocking while the bulk queue is full.
    /// Returns `false` if the writer has gone away (client disconnected).
    pub fn send_bulk(&self, msg: HostMsg) -> bool {
        self.bulk.send(msg).is_ok()
    }

    /// Replace any unsent desktop keyframe (e.g. `GuiFrameJpeg`) in the
    /// single-slot buffer so stale frames never pile up when the link is busy.
    /// Returns `false` if the writer has gone away.
    pub fn send_latest_desktop(&self, msg: HostMsg) -> bool {
        if let Ok(mut guard) = self.desktop_slot.lock() {
            *guard = Some(msg);
        } else {
            return false;
        }
        match self.desktop_notify.try_send(()) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(())) => true,
            Err(crossbeam_channel::TrySendError::Disconnected(())) => false,
        }
    }

    /// Flush everything queued so far and stop the writer thread.
    pub fn shutdown(self) {
        let handle = self.handle.lock().ok().and_then(|mut h| h.take());
        drop(self);
        if let Some(h) = handle {
            // Other clones (e.g. telemetry) may still hold senders; give the
            // writer a moment to drain, but never hang on exit.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while !h.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

fn writer_loop<W: Write>(
    sink: W,
    control: Receiver<HostMsg>,
    bulk: Receiver<HostMsg>,
    desktop_rx: Receiver<()>,
    desktop_slot: Arc<Mutex<Option<HostMsg>>>,
) {
    let mut out = BufWriter::with_capacity(256 * 1024, sink);
    loop {
        let msg = match control.try_recv() {
            Ok(m) => m,
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {
                if let Some(desktop_msg) = desktop_slot.lock().ok().and_then(|mut g| g.take()) {
                    desktop_msg
                } else {
                    // Nothing urgent pending: flush, then wait on any queue.
                    if out.flush().is_err() {
                        break;
                    }
                    select! {
                        recv(control) -> m => match m { Ok(m) => m, Err(_) => break },
                        recv(desktop_rx) -> r => match r {
                            Ok(()) => match desktop_slot.lock().ok().and_then(|mut g| g.take()) {
                                Some(m) => m,
                                None => continue,
                            },
                            Err(_) => continue,
                        },
                        recv(bulk) -> m => match m { Ok(m) => m, Err(_) => continue },
                    }
                }
            }
        };
        if let Err(e) = write_frame(&mut out, &msg) {
            log!("stdout write failed ({e}); client is gone, exiting");
            std::process::exit(0);
        }
    }
    let _ = out.flush();
}
