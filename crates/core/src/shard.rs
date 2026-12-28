//! A worker thread and the rooms that live on it.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use str0m::config::DtlsCert;

use crate::net::{Net, Packet};
use crate::peer::Ctx;
use crate::room::{Room, RoomMsg};
use crate::{FxHashMap, FxHashSet};

/// How often rooms update speakers, bitrates and timeouts.
const TICK: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_secs(5);

pub(crate) enum ShardMsg {
    Packet(Packet),
    Room(u64, RoomMsg),
    Create(u64, Box<Room>),
}

/// Sends work to a worker thread.
#[derive(Clone)]
pub(crate) struct ShardSender {
    tx: mpsc::Sender<ShardMsg>,
    queued: Arc<AtomicUsize>,
    /// Rooms hosted, for placing new ones.
    pub rooms: Arc<AtomicUsize>,
}

impl ShardSender {
    pub fn send(&self, m: ShardMsg) {
        self.queued.fetch_add(1, Relaxed);
        let _ = self.tx.send(m);
    }
    pub fn queued(&self) -> usize {
        self.queued.load(Relaxed)
    }
}

pub(crate) fn spawn(
    index: usize,
    net: Arc<Net>,
    cert: DtlsCert,
    epoch: Instant,
    next_peer: Arc<AtomicU64>,
) -> std::io::Result<ShardSender> {
    let (tx, rx) = mpsc::channel();
    let sender = ShardSender { tx, queued: Default::default(), rooms: Default::default() };
    let ctx = Ctx {
        net,
        shard: sender.clone(),
        cert,
        epoch,
        peer_rooms: Default::default(),
        timers: BinaryHeap::new(),
        next_peer,
    };
    std::thread::Builder::new()
        .name(format!("meetkit-media-{index}"))
        .spawn(move || run(ctx, rx))?;
    Ok(sender)
}

fn run(mut ctx: Ctx, rx: mpsc::Receiver<ShardMsg>) {
    let mut rooms: FxHashMap<u64, Box<Room>> = Default::default();
    let mut touched: FxHashSet<u64> = Default::default();
    let mut next_tick = Instant::now() + TICK;
    loop {
        let now = Instant::now();
        let mut deadline = if rooms.is_empty() { now + IDLE } else { next_tick };
        if let Some(Reverse((t, _))) = ctx.timers.peek() {
            deadline = deadline.min(*t);
        }
        let mut msg = match rx.recv_timeout(deadline.saturating_duration_since(now)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };

        // Handle a batch, then send once per connection instead of once per packet.
        let mut handled = 0;
        while let Some(m) = msg {
            ctx.shard.queued.fetch_sub(1, Relaxed);
            match m {
                ShardMsg::Packet(p) => {
                    if let Some(&key) = ctx.peer_rooms.get(&p.peer)
                        && let Some(room) = rooms.get_mut(&key)
                    {
                        room.on_packet(&mut ctx, p);
                        touched.insert(key);
                    }
                }
                ShardMsg::Room(key, m) => {
                    if let Some(room) = rooms.get_mut(&key) {
                        room.on_message(&mut ctx, m);
                        touched.insert(key);
                    }
                }
                ShardMsg::Create(key, room) => {
                    if rooms.is_empty() {
                        next_tick = Instant::now() + TICK;
                    }
                    rooms.insert(key, room);
                    touched.insert(key);
                }
            }
            handled += 1;
            msg = if handled < 128 { rx.try_recv().ok() } else { None };
        }

        let now = Instant::now();
        while let Some(&Reverse((t, peer))) = ctx.timers.peek() {
            if t > now {
                break;
            }
            ctx.timers.pop();
            if let Some(&key) = ctx.peer_rooms.get(&peer)
                && let Some(room) = rooms.get_mut(&key)
            {
                room.on_timer(&mut ctx, peer, t, now);
                touched.insert(key);
            }
        }
        if now >= next_tick {
            next_tick = now + TICK;
            for (key, room) in rooms.iter_mut() {
                room.tick(&mut ctx, now);
                touched.insert(*key);
            }
        }

        for key in touched.drain() {
            let Some(room) = rooms.get_mut(&key) else { continue };
            room.flush(&mut ctx, now);
            if room.is_finished() {
                rooms.remove(&key);
                ctx.shard.rooms.fetch_sub(1, Relaxed);
            }
        }
    }
}
