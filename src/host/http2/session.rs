//! An HTTP/2 connection (RFC 9113) without I/O: the bytes read from the
//! transport go into [`Session::receive`], the API calls ([`Session::request`],
//! [`Session::send_headers`], [`Session::send_data`], ...) queue frames, and
//! [`Session::take_output`] / [`Session::take_events`] hand back the bytes to
//! write and what happened, in order.
//!
//! It owns the framing (frame layout, HEADERS + CONTINUATION, padding,
//! PRIORITY parsed and ignored), HPACK, the stream state machine,
//! connection and stream flow control in both directions (DATA waits for
//! window; WINDOW_UPDATEs go out as received data is taken), SETTINGS with
//! their acknowledgements, PING, GOAWAY, RST_STREAM, the peer's concurrency
//! limit (requests beyond it wait for a slot), and the header checks of
//! RFC 9113 §8 on what it receives.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use super::hpack::{Decoder, Encoder, Field};

/// The client connection preface.
pub(crate) const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

// Frame types.
const DATA: u8 = 0x0;
const HEADERS: u8 = 0x1;
const PRIORITY: u8 = 0x2;
const RST_STREAM: u8 = 0x3;
const SETTINGS: u8 = 0x4;
const PUSH_PROMISE: u8 = 0x5;
const PING: u8 = 0x6;
const GOAWAY: u8 = 0x7;
const WINDOW_UPDATE: u8 = 0x8;
const CONTINUATION: u8 = 0x9;

// Flags.
const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY_FLAG: u8 = 0x20;

// Error codes.
pub(crate) const NO_ERROR: u32 = 0x0;
pub(crate) const PROTOCOL_ERROR: u32 = 0x1;
pub(crate) const FLOW_CONTROL_ERROR: u32 = 0x3;
pub(crate) const STREAM_CLOSED: u32 = 0x5;
pub(crate) const FRAME_SIZE_ERROR: u32 = 0x6;
pub(crate) const REFUSED_STREAM: u32 = 0x7;
pub(crate) const CANCEL: u32 = 0x8;
pub(crate) const COMPRESSION_ERROR: u32 = 0x9;
pub(crate) const ENHANCE_YOUR_CALM: u32 = 0xb;

const MAX_WINDOW: i64 = (1 << 31) - 1;
const MAX_STREAM_ID: u32 = (1 << 31) - 1;
/// A header block (HEADERS + CONTINUATIONs) larger than this is refused.
const MAX_HEADER_BLOCK: usize = 1 << 20;

/// The SETTINGS parameters (RFC 9113 §6.5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub(crate) header_table_size: u32,
    pub(crate) enable_push: bool,
    pub(crate) max_concurrent_streams: u32,
    pub(crate) initial_window_size: u32,
    pub(crate) max_frame_size: u32,
    pub(crate) max_header_list_size: u32,
    pub(crate) enable_connect_protocol: bool,
}

impl Default for Settings {
    /// The protocol's initial values.
    fn default() -> Self {
        Settings {
            header_table_size: 4096,
            enable_push: true,
            max_concurrent_streams: u32::MAX,
            initial_window_size: 65535,
            max_frame_size: 16384,
            max_header_list_size: u32::MAX,
            enable_connect_protocol: false,
        }
    }
}

impl Settings {
    /// The parameters that differ from `base`, as `(id, value)` pairs.
    fn diff(&self, base: &Settings) -> Vec<(u16, u32)> {
        let mut v = Vec::new();
        let pairs = [
            (1, self.header_table_size, base.header_table_size),
            (2, u32::from(self.enable_push), u32::from(base.enable_push)),
            (3, self.max_concurrent_streams, base.max_concurrent_streams),
            (4, self.initial_window_size, base.initial_window_size),
            (5, self.max_frame_size, base.max_frame_size),
            (6, self.max_header_list_size, base.max_header_list_size),
            (
                8,
                u32::from(self.enable_connect_protocol),
                u32::from(base.enable_connect_protocol),
            ),
        ];
        for (id, a, b) in pairs {
            if a != b {
                v.push((id, a));
            }
        }
        v
    }

    /// Applies one received parameter; `Err` is the connection error code.
    fn apply(&mut self, id: u16, value: u32) -> Result<(), u32> {
        match id {
            1 => self.header_table_size = value,
            2 => {
                if value > 1 {
                    return Err(PROTOCOL_ERROR);
                }
                self.enable_push = value == 1;
            }
            3 => self.max_concurrent_streams = value,
            4 => {
                if i64::from(value) > MAX_WINDOW {
                    return Err(FLOW_CONTROL_ERROR);
                }
                self.initial_window_size = value;
            }
            5 => {
                if !(16384..=16_777_215).contains(&value) {
                    return Err(PROTOCOL_ERROR);
                }
                self.max_frame_size = value;
            }
            6 => self.max_header_list_size = value,
            8 => {
                if value > 1 {
                    return Err(PROTOCOL_ERROR);
                }
                self.enable_connect_protocol = value == 1;
            }
            // (Unknown parameters are ignored.)
            _ => {}
        }
        Ok(())
    }
}

/// What a received header block is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A request's headers (a new stream, on a server).
    Request,
    /// A response's final headers.
    Response,
    /// A 1xx response.
    Informational,
    /// Trailers (a second block, ending the stream).
    Trailers,
}

/// What happened, for the embedder.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A header block on stream `id`.
    Headers {
        id: u32,
        fields: Vec<Field>,
        end: bool,
        kind: Kind,
    },
    /// Data on stream `id` (`end`: the peer is done sending).
    Data { id: u32, data: Vec<u8>, end: bool },
    /// Stream `id` is closed: both sides ended, or a RST_STREAM went
    /// either way (`code`; `remote`: the peer sent it).
    Close { id: u32, code: u32, remote: bool },
    /// Everything queued on stream `id` has been framed.
    Drain { id: u32 },
    /// The peer's SETTINGS arrived (and were acknowledged).
    Settings,
    /// The peer acknowledged our oldest unacknowledged SETTINGS.
    SettingsAck,
    /// A PING (`ack`: the answer to ours).
    Ping { payload: [u8; 8], ack: bool },
    /// The peer sent GOAWAY.
    Goaway { code: u32, last: u32, data: Vec<u8> },
    /// A connection error: GOAWAY with `code` has been queued and the
    /// session takes no more input.
    Error { code: u32, msg: &'static str },
}

/// A header field to send.
#[derive(Clone, Debug)]
pub(crate) struct OutField {
    pub(crate) name: Vec<u8>,
    pub(crate) value: Vec<u8>,
    pub(crate) sensitive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// A local stream whose HEADERS wait for a concurrency slot.
    Waiting,
    Open,
    HalfClosedLocal,
    HalfClosedRemote,
}

#[derive(Debug)]
struct Stream {
    state: State,
    local: bool,
    send_window: i64,
    recv_window: i64,
    /// Received bytes not yet given back with a WINDOW_UPDATE.
    recv_unacked: u32,
    out: VecDeque<Vec<u8>>,
    /// Bytes of `out`'s front already sent.
    out_off: usize,
    out_len: usize,
    /// The stream ends (END_STREAM, or `trailers`) once `out` is sent.
    end_pending: bool,
    trailers: Option<Vec<OutField>>,
    /// A [`Event::Drain`] is owed when `out` empties.
    want_drain: bool,
    /// A final (non-1xx) header block has arrived.
    got_headers: bool,
    /// The HEADERS of a waiting local stream, and their END_STREAM.
    waiting: Option<(Vec<OutField>, bool)>,
    /// Our first header block went out (DATA may follow).
    sent_headers: bool,
}

/// An HTTP/2 connection's state.
#[derive(Debug)]
pub(crate) struct Session {
    server: bool,
    /// Bytes read but not yet a whole frame (or the preface).
    inbuf: Vec<u8>,
    preface_left: usize,
    /// Whether the peer's first SETTINGS has arrived.
    got_settings: bool,
    out: Vec<u8>,
    events: Vec<Event>,
    /// Our acknowledged settings, and those sent but not yet acknowledged.
    local: Settings,
    pending_local: VecDeque<Settings>,
    remote: Settings,
    encoder: Encoder,
    decoder: Decoder,
    conn_send_window: i64,
    conn_recv_window: i64,
    conn_recv_unacked: u32,
    /// The connection receive window we keep topping up to.
    conn_recv_target: u32,
    streams: BTreeMap<u32, Stream>,
    next_id: u32,
    last_peer_id: u32,
    /// Local streams waiting for a concurrency slot, in id order.
    waiting: VecDeque<u32>,
    /// A header block being continued: stream, accumulated bytes,
    /// END_STREAM, and the promised stream of a PUSH_PROMISE.
    continuation: Option<(u32, Vec<u8>, bool, Option<u32>)>,
    goaway_sent: Option<u32>,
    goaway_received: Option<u32>,
    /// A connection error occurred: input is ignored.
    dead: bool,
    /// The stream after which [`Session::flush`] starts (round-robin).
    cursor: u32,
}

impl Session {
    /// A session with our `settings` queued (after the preface, on a
    /// client).
    pub(crate) fn new(server: bool, settings: Settings) -> Self {
        let mut s = Session {
            server,
            inbuf: Vec::new(),
            preface_left: if server { PREFACE.len() } else { 0 },
            got_settings: false,
            out: Vec::new(),
            events: Vec::new(),
            local: Settings::default(),
            pending_local: VecDeque::new(),
            remote: Settings::default(),
            encoder: Encoder::new(4096),
            decoder: Decoder::new(4096),
            conn_send_window: 65535,
            conn_recv_window: 65535,
            conn_recv_unacked: 0,
            conn_recv_target: 65535,
            streams: BTreeMap::new(),
            next_id: if server { 2 } else { 1 },
            last_peer_id: 0,
            waiting: VecDeque::new(),
            continuation: None,
            goaway_sent: None,
            goaway_received: None,
            dead: false,
            cursor: 0,
        };
        if !server {
            s.out.extend_from_slice(PREFACE);
        }
        // (Always a SETTINGS frame first, even an empty one.)
        s.send_settings(settings, true);
        s
    }

    pub(crate) fn is_server(&self) -> bool {
        self.server
    }

    /// The settings in force for us (acknowledged by the peer).
    pub(crate) fn local_settings(&self) -> Settings {
        self.local
    }

    /// The latest settings we sent (acknowledged or not).
    pub(crate) fn latest_local_settings(&self) -> Settings {
        self.latest_local()
    }

    fn latest_local(&self) -> Settings {
        self.pending_local.back().copied().unwrap_or(self.local)
    }

    pub(crate) fn remote_settings(&self) -> Settings {
        self.remote
    }

    pub(crate) fn pending_settings_acks(&self) -> usize {
        self.pending_local.len()
    }

    /// Queues a SETTINGS frame announcing `settings`.
    pub(crate) fn send_settings(&mut self, settings: Settings, always: bool) {
        let base = if always {
            Settings::default()
        } else {
            self.latest_local()
        };
        let diff = settings.diff(&base);
        let mut payload = Vec::with_capacity(diff.len() * 6);
        for (id, v) in diff {
            payload.extend_from_slice(&id.to_be_bytes());
            payload.extend_from_slice(&v.to_be_bytes());
        }
        self.frame(SETTINGS, 0, 0, &payload);
        self.pending_local.push_back(settings);
    }

    /// Takes the bytes to write to the transport.
    pub(crate) fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out)
    }

    /// Takes the events since the last call.
    pub(crate) fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }

    pub(crate) fn has_output(&self) -> bool {
        !self.out.is_empty() || !self.events.is_empty()
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead
    }

    pub(crate) fn goaway_received(&self) -> Option<u32> {
        self.goaway_received
    }

    pub(crate) fn last_peer_id(&self) -> u32 {
        self.last_peer_id
    }

    pub(crate) fn next_stream_id(&self) -> u32 {
        self.next_id
    }

    pub(crate) fn conn_send_window(&self) -> i64 {
        self.conn_send_window
    }

    pub(crate) fn conn_recv_window(&self) -> i64 {
        self.conn_recv_window
    }

    pub(crate) fn conn_recv_target(&self) -> u32 {
        self.conn_recv_target
    }

    pub(crate) fn conn_recv_unacked(&self) -> u32 {
        self.conn_recv_unacked
    }

    pub(crate) fn deflate_table_size(&self) -> usize {
        self.encoder.table_size()
    }

    pub(crate) fn inflate_table_size(&self) -> usize {
        self.decoder.table_size()
    }

    /// Bytes queued on all streams but not yet framed.
    pub(crate) fn queued(&self) -> usize {
        self.streams.values().map(|s| s.out_len).sum()
    }

    /// Stream `id`'s state as nghttp2 numbers it (1 idle ... 7 closed),
    /// its send and receive windows, and its queued bytes.
    pub(crate) fn stream_info(&self, id: u32) -> Option<(u32, i64, i64, usize)> {
        let s = self.streams.get(&id)?;
        let st = match s.state {
            State::Waiting => 1,
            State::Open => 2,
            State::HalfClosedLocal => 5,
            State::HalfClosedRemote => 6,
        };
        Some((st, s.send_window, s.recv_window, s.out_len))
    }

    /// Streams open (or waiting to open).
    pub(crate) fn stream_count(&self) -> usize {
        self.streams.len()
    }

    // ------------------------------------------------------------ output

    fn frame(&mut self, ty: u8, flags: u8, id: u32, payload: &[u8]) {
        let len = payload.len() as u32;
        self.out.extend_from_slice(&len.to_be_bytes()[1..]);
        self.out.push(ty);
        self.out.push(flags);
        self.out
            .extend_from_slice(&(id & MAX_STREAM_ID).to_be_bytes());
        self.out.extend_from_slice(payload);
    }

    /// Encodes and queues a header block (HEADERS + CONTINUATIONs).
    fn header_block(&mut self, id: u32, fields: &[OutField], end_stream: bool) {
        let mut block = Vec::new();
        self.encoder.encode(
            fields
                .iter()
                .map(|f| (f.name.as_slice(), f.value.as_slice(), f.sensitive)),
            &mut block,
        );
        let max = self.remote.max_frame_size as usize;
        let mut chunks = block.chunks(max).peekable();
        let first = chunks.next().unwrap_or(&[]);
        let mut flags = if end_stream { END_STREAM } else { 0 };
        if chunks.peek().is_none() {
            flags |= END_HEADERS;
        }
        self.frame(HEADERS, flags, id, first);
        while let Some(c) = chunks.next() {
            let f = if chunks.peek().is_none() {
                END_HEADERS
            } else {
                0
            };
            self.frame(CONTINUATION, f, id, c);
        }
    }

    fn rst_frame(&mut self, id: u32, code: u32) {
        self.frame(RST_STREAM, 0, id, &code.to_be_bytes());
    }

    fn window_update(&mut self, id: u32, n: u32) {
        self.frame(WINDOW_UPDATE, 0, id, &n.to_be_bytes());
    }

    /// Resets stream `id` with `code` from our side and forgets it.
    fn reset(&mut self, id: u32, code: u32) {
        self.rst_frame(id, code);
        if self.streams.remove(&id).is_some() {
            self.waiting.retain(|w| *w != id);
            self.events.push(Event::Close {
                id,
                code,
                remote: false,
            });
        }
    }

    /// A connection error: GOAWAY, and no more input.
    fn conn_error(&mut self, code: u32, msg: &'static str) {
        if self.dead {
            return;
        }
        self.dead = true;
        self.inbuf.clear();
        let last = self.last_peer_id;
        self.goaway_frame(code, last, &[]);
        self.events.push(Event::Error { code, msg });
    }

    fn goaway_frame(&mut self, code: u32, last: u32, data: &[u8]) {
        let mut p = Vec::with_capacity(8 + data.len());
        p.extend_from_slice(&(last & MAX_STREAM_ID).to_be_bytes());
        p.extend_from_slice(&code.to_be_bytes());
        p.extend_from_slice(data);
        self.frame(GOAWAY, 0, 0, &p);
    }

    fn new_stream(&self, local: bool) -> Stream {
        Stream {
            state: State::Open,
            local,
            send_window: i64::from(self.remote.initial_window_size),
            recv_window: i64::from(self.latest_local().initial_window_size),
            recv_unacked: 0,
            out: VecDeque::new(),
            out_off: 0,
            out_len: 0,
            end_pending: false,
            trailers: None,
            want_drain: false,
            got_headers: false,
            waiting: None,
            sent_headers: local,
        }
    }

    /// Local streams counted against the peer's concurrency limit.
    fn active_local(&self) -> usize {
        self.streams
            .values()
            .filter(|s| s.local && s.state != State::Waiting)
            .count()
    }

    // ------------------------------------------------------------ API

    /// Opens a stream with request (or pushed) `fields`; its id, or `Err`
    /// with the reason: `"goaway"` after the peer's GOAWAY, `"ids"` when
    /// the ids ran out, `"dead"` after a connection error.
    pub(crate) fn request(
        &mut self,
        fields: Vec<OutField>,
        end_stream: bool,
    ) -> Result<u32, &'static str> {
        if self.dead {
            return Err("dead");
        }
        if self.goaway_received.is_some() {
            return Err("goaway");
        }
        let id = self.next_id;
        if id > MAX_STREAM_ID {
            return Err("ids");
        }
        self.next_id += 2;
        let mut s = self.new_stream(true);
        s.state = State::Waiting;
        s.waiting = Some((fields, end_stream));
        self.streams.insert(id, s);
        self.waiting.push_back(id);
        self.open_waiting();
        Ok(id)
    }

    /// Sends the HEADERS of waiting local streams while the peer's limit
    /// allows.
    fn open_waiting(&mut self) {
        while let Some(&id) = self.waiting.front() {
            if self.active_local() >= self.remote.max_concurrent_streams as usize {
                break;
            }
            self.waiting.pop_front();
            let Some(s) = self.streams.get_mut(&id) else {
                continue;
            };
            let (fields, end) = s.waiting.take().unwrap_or_default();
            s.state = State::Open;
            self.header_block(id, &fields, end);
            if end {
                self.local_ended(id);
            }
        }
        self.flush();
    }

    /// Sends a header block on stream `id`: the response (or, after data,
    /// trailers, which wait for the queued data and end the stream).
    /// `false` if the stream is gone or already ended.
    pub(crate) fn send_headers(
        &mut self,
        id: u32,
        fields: Vec<OutField>,
        end_stream: bool,
    ) -> bool {
        let Some(s) = self.streams.get_mut(&id) else {
            return false;
        };
        if matches!(s.state, State::HalfClosedLocal | State::Waiting) || s.end_pending {
            return false;
        }
        if s.out_len > 0 {
            // (Data is still queued: these end the stream after it.)
            s.trailers = Some(fields);
            s.end_pending = true;
            self.flush();
            return true;
        }
        s.sent_headers = true;
        self.header_block(id, &fields, end_stream);
        if end_stream {
            self.local_ended(id);
        } else {
            self.flush();
        }
        true
    }

    /// Sends trailers on stream `id` once its queued data is out.
    pub(crate) fn send_trailers(&mut self, id: u32, fields: Vec<OutField>) -> bool {
        let Some(s) = self.streams.get_mut(&id) else {
            return false;
        };
        if matches!(s.state, State::HalfClosedLocal) || s.end_pending {
            return false;
        }
        s.trailers = Some(fields);
        s.end_pending = true;
        self.flush();
        true
    }

    /// Queues `data` on stream `id` (ending it if `end`); whether all of
    /// it went out at once (else a [`Event::Drain`] follows when it has).
    /// `None` if the stream is gone or ended.
    pub(crate) fn send_data(&mut self, id: u32, data: Vec<u8>, end: bool) -> Option<bool> {
        let s = self.streams.get_mut(&id)?;
        if matches!(s.state, State::HalfClosedLocal) || s.end_pending {
            return None;
        }
        if !data.is_empty() {
            s.out_len += data.len();
            s.out.push_back(data);
        }
        if end {
            s.end_pending = true;
        }
        self.flush();
        match self.streams.get_mut(&id) {
            Some(s) if s.out_len > 0 => {
                s.want_drain = true;
                Some(false)
            }
            _ => Some(true),
        }
    }

    /// Resets stream `id` with `code` (a no-op for a closed stream).
    pub(crate) fn rst(&mut self, id: u32, code: u32) {
        if self.streams.contains_key(&id) {
            let waiting = self
                .streams
                .get(&id)
                .is_some_and(|s| s.state == State::Waiting);
            if waiting {
                // (Never opened on the wire: nothing to reset there.)
                self.streams.remove(&id);
                self.waiting.retain(|w| *w != id);
                self.events.push(Event::Close {
                    id,
                    code,
                    remote: false,
                });
            } else {
                self.reset(id, code);
            }
            self.open_waiting();
        }
    }

    pub(crate) fn ping(&mut self, payload: [u8; 8]) {
        self.frame(PING, 0, 0, &payload);
    }

    /// Sends GOAWAY (`last` defaults to the last stream the peer opened).
    pub(crate) fn goaway(&mut self, code: u32, last: Option<u32>, data: &[u8]) {
        let last = last.unwrap_or(self.last_peer_id);
        self.goaway_sent = Some(last);
        self.goaway_frame(code, last, data);
    }

    /// Raises (or lowers) the connection's receive window to `size`.
    pub(crate) fn set_local_window_size(&mut self, size: u32) {
        let size = size.min(MAX_WINDOW as u32);
        let delta = i64::from(size) - i64::from(self.conn_recv_target);
        self.conn_recv_target = size;
        if delta > 0 {
            self.conn_recv_window += delta;
            self.window_update(0, delta as u32);
        }
    }

    // ------------------------------------------------------------ flushing

    /// Frames queued data while the windows allow, round-robin over the
    /// streams, then pending trailers / END_STREAMs.
    fn flush(&mut self) {
        let max = self.remote.max_frame_size as usize;
        let ids: Vec<u32> = {
            let after = self
                .streams
                .range(self.cursor.saturating_add(1)..)
                .map(|(k, _)| *k);
            let before = self.streams.range(..=self.cursor).map(|(k, _)| *k);
            after.chain(before).collect()
        };
        loop {
            let mut progressed = false;
            for &id in &ids {
                let conn = self.conn_send_window;
                let Some(s) = self.streams.get_mut(&id) else {
                    continue;
                };
                if s.state == State::Waiting || s.state == State::HalfClosedLocal || !s.sent_headers
                {
                    continue;
                }
                let mut chunk = Vec::new();
                if s.out_len > 0 {
                    let room = conn.min(s.send_window);
                    if room <= 0 {
                        continue;
                    }
                    let n = (room as usize).min(max).min(s.out_len);
                    chunk.reserve(n);
                    while chunk.len() < n {
                        let front = s.out.front().expect("queued bytes");
                        let take = (n - chunk.len()).min(front.len() - s.out_off);
                        chunk.extend_from_slice(&front[s.out_off..s.out_off + take]);
                        s.out_off += take;
                        if s.out_off == front.len() {
                            s.out.pop_front();
                            s.out_off = 0;
                        }
                    }
                    s.out_len -= n;
                    s.send_window -= n as i64;
                } else if !s.end_pending {
                    continue;
                }
                let done = s.out_len == 0;
                let drain = done && s.want_drain;
                if drain {
                    s.want_drain = false;
                }
                let end_now = done && s.end_pending;
                let trailers = if end_now { s.trailers.take() } else { None };
                let n = chunk.len();
                self.conn_send_window -= n as i64;
                if n > 0 || (end_now && trailers.is_none()) {
                    let flags = if end_now && trailers.is_none() {
                        END_STREAM
                    } else {
                        0
                    };
                    self.frame(DATA, flags, id, &chunk);
                }
                if let Some(t) = trailers {
                    self.header_block(id, &t, true);
                }
                if drain {
                    self.events.push(Event::Drain { id });
                }
                self.cursor = id;
                progressed = true;
                if end_now {
                    self.local_ended(id);
                }
            }
            if !progressed {
                break;
            }
        }
    }

    /// We sent END_STREAM on `id`.
    fn local_ended(&mut self, id: u32) {
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        s.end_pending = false;
        match s.state {
            State::HalfClosedRemote => self.closed(id),
            _ => s.state = State::HalfClosedLocal,
        }
    }

    /// The peer sent END_STREAM on `id`.
    fn remote_ended(&mut self, id: u32) {
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        match s.state {
            State::HalfClosedLocal => self.closed(id),
            _ => s.state = State::HalfClosedRemote,
        }
    }

    /// Both sides ended `id`.
    fn closed(&mut self, id: u32) {
        if self.streams.remove(&id).is_some() {
            self.events.push(Event::Close {
                id,
                code: NO_ERROR,
                remote: false,
            });
            if self.server == id.is_multiple_of(2) {
                self.open_waiting();
            }
        }
    }

    // ------------------------------------------------------------ input

    /// Processes bytes read from the transport.
    pub(crate) fn receive(&mut self, data: &[u8]) {
        if self.dead {
            return;
        }
        self.inbuf.extend_from_slice(data);
        let mut pos = 0;
        if self.preface_left > 0 {
            let start = PREFACE.len() - self.preface_left;
            let n = self.preface_left.min(self.inbuf.len());
            if self.inbuf[..n] != PREFACE[start..start + n] {
                self.conn_error(PROTOCOL_ERROR, "bad connection preface");
                return;
            }
            self.preface_left -= n;
            pos = n;
        }
        while !self.dead && self.inbuf.len() - pos >= 9 {
            let h = &self.inbuf[pos..pos + 9];
            let len = (usize::from(h[0]) << 16) | (usize::from(h[1]) << 8) | usize::from(h[2]);
            let ty = h[3];
            let flags = h[4];
            let id = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & MAX_STREAM_ID;
            let limit = self
                .latest_local()
                .max_frame_size
                .max(self.local.max_frame_size) as usize;
            if len > limit {
                self.conn_error(FRAME_SIZE_ERROR, "frame too large");
                return;
            }
            if self.inbuf.len() - pos < 9 + len {
                break;
            }
            let payload = self.inbuf[pos + 9..pos + 9 + len].to_vec();
            pos += 9 + len;
            self.on_frame(ty, flags, id, &payload);
        }
        if self.dead {
            self.inbuf.clear();
        } else {
            self.inbuf.drain(..pos);
        }
    }

    fn on_frame(&mut self, ty: u8, flags: u8, id: u32, p: &[u8]) {
        if !self.got_settings {
            if ty != SETTINGS || flags & ACK != 0 {
                self.conn_error(PROTOCOL_ERROR, "the first frame was not SETTINGS");
                return;
            }
            self.got_settings = true;
        }
        if let Some((cid, ..)) = &self.continuation
            && (ty != CONTINUATION || id != *cid)
        {
            self.conn_error(PROTOCOL_ERROR, "a header block was interrupted");
            return;
        }
        match ty {
            DATA => self.on_data(flags, id, p),
            HEADERS => self.on_headers(flags, id, p),
            PRIORITY => {
                if id == 0 {
                    self.conn_error(PROTOCOL_ERROR, "PRIORITY on stream 0");
                } else if p.len() != 5 {
                    self.reset(id, FRAME_SIZE_ERROR);
                }
            }
            RST_STREAM => self.on_rst(id, p),
            SETTINGS => self.on_settings(flags, id, p),
            PUSH_PROMISE => self.on_push_promise(flags, id, p),
            PING => {
                if id != 0 {
                    self.conn_error(PROTOCOL_ERROR, "PING on a stream");
                } else if p.len() != 8 {
                    self.conn_error(FRAME_SIZE_ERROR, "bad PING length");
                } else {
                    let mut payload = [0u8; 8];
                    payload.copy_from_slice(p);
                    let ack = flags & ACK != 0;
                    if !ack {
                        self.frame(PING, ACK, 0, &payload);
                    }
                    self.events.push(Event::Ping { payload, ack });
                }
            }
            GOAWAY => self.on_goaway(id, p),
            WINDOW_UPDATE => self.on_window_update(id, p),
            CONTINUATION => self.on_continuation(flags, id, p),
            // (Unknown frame types are ignored.)
            _ => {}
        }
    }

    /// Strips the padding of a PADDED frame.
    fn unpad<'a>(&mut self, flags: u8, p: &'a [u8]) -> Option<&'a [u8]> {
        if flags & PADDED == 0 {
            return Some(p);
        }
        let Some((&pad, rest)) = p.split_first() else {
            self.conn_error(FRAME_SIZE_ERROR, "padded frame without a pad length");
            return None;
        };
        if usize::from(pad) > rest.len() {
            self.conn_error(PROTOCOL_ERROR, "padding longer than the frame");
            return None;
        }
        Some(&rest[..rest.len() - usize::from(pad)])
    }

    /// Whether `id` names a stream that was never opened (by either side).
    fn is_idle(&self, id: u32) -> bool {
        let peer_parity = if self.server { 1 } else { 0 };
        if id & 1 == peer_parity {
            id > self.last_peer_id
        } else {
            id >= self.next_id
        }
    }

    fn on_data(&mut self, flags: u8, id: u32, p: &[u8]) {
        if id == 0 {
            self.conn_error(PROTOCOL_ERROR, "DATA on stream 0");
            return;
        }
        let len = p.len() as i64;
        // (The whole frame, padding included, counts against the windows.)
        self.conn_recv_window -= len;
        if self.conn_recv_window < 0 {
            self.conn_error(FLOW_CONTROL_ERROR, "the connection window was exceeded");
            return;
        }
        self.conn_consumed(p.len() as u32);
        let Some(body) = self.unpad(flags, p) else {
            return;
        };
        let body = body.to_vec();
        let end = flags & END_STREAM != 0;
        let receiving = self.streams.get(&id).map(|s| {
            matches!(s.state, State::Open | State::HalfClosedLocal)
                && (s.got_headers || !s.local || self.server)
        });
        match receiving {
            Some(true) => {}
            Some(false) => {
                self.reset(id, STREAM_CLOSED);
                return;
            }
            None => {
                if self.is_idle(id) {
                    self.conn_error(PROTOCOL_ERROR, "DATA on an idle stream");
                }
                // (DATA racing our RST_STREAM is dropped.)
                return;
            }
        }
        let target = self.latest_local().initial_window_size;
        let s = self.streams.get_mut(&id).expect("checked above");
        s.recv_window -= len;
        if s.recv_window < 0 {
            self.reset(id, FLOW_CONTROL_ERROR);
            return;
        }
        if !end {
            s.recv_unacked += len as u32;
            if s.recv_unacked >= target / 2 {
                let n = s.recv_unacked;
                s.recv_unacked = 0;
                s.recv_window += i64::from(n);
                self.window_update(id, n);
            }
        }
        if !body.is_empty() || end {
            self.events.push(Event::Data {
                id,
                data: body,
                end,
            });
        }
        if end {
            self.remote_ended(id);
        }
    }

    /// Connection-level receive accounting: tops the window back up once
    /// half of it is used.
    fn conn_consumed(&mut self, n: u32) {
        self.conn_recv_unacked += n;
        if self.conn_recv_unacked >= self.conn_recv_target / 2 {
            let n = self.conn_recv_unacked;
            self.conn_recv_unacked = 0;
            self.conn_recv_window += i64::from(n);
            self.window_update(0, n);
        }
    }

    fn on_headers(&mut self, flags: u8, id: u32, p: &[u8]) {
        if id == 0 {
            self.conn_error(PROTOCOL_ERROR, "HEADERS on stream 0");
            return;
        }
        let Some(mut frag) = self.unpad(flags, p) else {
            return;
        };
        if flags & PRIORITY_FLAG != 0 {
            if frag.len() < 5 {
                self.conn_error(FRAME_SIZE_ERROR, "HEADERS too short for its priority");
                return;
            }
            frag = &frag[5..];
        }
        let end = flags & END_STREAM != 0;
        if flags & END_HEADERS == 0 {
            self.continuation = Some((id, frag.to_vec(), end, None));
            return;
        }
        let block = frag.to_vec();
        self.on_header_block(id, &block, end, None);
    }

    fn on_continuation(&mut self, flags: u8, id: u32, p: &[u8]) {
        let Some((cid, mut block, end, promised)) = self.continuation.take() else {
            self.conn_error(PROTOCOL_ERROR, "CONTINUATION without a header block");
            return;
        };
        debug_assert_eq!(cid, id);
        block.extend_from_slice(p);
        if block.len() > MAX_HEADER_BLOCK {
            self.conn_error(ENHANCE_YOUR_CALM, "header block too large");
            return;
        }
        if flags & END_HEADERS == 0 {
            self.continuation = Some((id, block, end, promised));
            return;
        }
        self.on_header_block(id, &block, end, promised);
    }

    fn on_push_promise(&mut self, flags: u8, id: u32, p: &[u8]) {
        if self.server || !self.latest_local().enable_push && !self.local.enable_push {
            self.conn_error(PROTOCOL_ERROR, "unexpected PUSH_PROMISE");
            return;
        }
        let Some(frag) = self.unpad(flags, p) else {
            return;
        };
        if frag.len() < 4 {
            self.conn_error(FRAME_SIZE_ERROR, "PUSH_PROMISE too short");
            return;
        }
        let promised = u32::from_be_bytes([frag[0], frag[1], frag[2], frag[3]]) & MAX_STREAM_ID;
        let rest = frag[4..].to_vec();
        if flags & END_HEADERS == 0 {
            self.continuation = Some((id, rest, false, Some(promised)));
            return;
        }
        self.on_header_block(id, &rest, false, Some(promised));
    }

    /// A complete header block: decoded (always, for the HPACK state),
    /// checked, and delivered.
    fn on_header_block(&mut self, id: u32, block: &[u8], end: bool, promised: Option<u32>) {
        let max_list = (self.local.max_header_list_size as usize)
            .max(self.latest_local().max_header_list_size as usize)
            .saturating_mul(2)
            .max(1 << 16);
        let fields = match self.decoder.decode(block, max_list) {
            Ok(f) => f,
            Err(_) => {
                self.conn_error(COMPRESSION_ERROR, "header block decoding failed");
                return;
            }
        };
        if let Some(pid) = promised {
            // Server push is not supported: the promised stream is refused.
            if !pid.is_multiple_of(2) || pid <= self.last_peer_id {
                self.conn_error(PROTOCOL_ERROR, "bad promised stream id");
                return;
            }
            self.last_peer_id = pid;
            self.rst_frame(pid, CANCEL);
            return;
        }
        if let Some(s) = self.streams.get(&id) {
            if matches!(s.state, State::HalfClosedRemote) {
                self.reset(id, STREAM_CLOSED);
                return;
            }
            // A response (on a client), or trailers.
            let kind = if s.local && !s.got_headers {
                match check_response(&fields, end) {
                    Ok(k) => k,
                    Err(()) => {
                        self.reset(id, PROTOCOL_ERROR);
                        return;
                    }
                }
            } else {
                if !end || check_trailers(&fields).is_err() {
                    self.reset(id, PROTOCOL_ERROR);
                    return;
                }
                Kind::Trailers
            };
            if kind == Kind::Response {
                self.streams.get_mut(&id).expect("present").got_headers = true;
            }
            self.events.push(Event::Headers {
                id,
                fields,
                end,
                kind,
            });
            if end {
                self.remote_ended(id);
            }
            return;
        }
        // A new stream from the peer (a request, on a server).
        if !self.is_idle(id) {
            // (A stream already closed — most likely one we just reset —
            // is ignored.)
            return;
        }
        if !self.server || id.is_multiple_of(2) {
            self.conn_error(PROTOCOL_ERROR, "the peer opened a stream it may not");
            return;
        }
        self.last_peer_id = id;
        if self.goaway_sent.is_some_and(|last| id > last) {
            return;
        }
        let open = self.streams.values().filter(|s| !s.local).count();
        if open >= self.latest_local().max_concurrent_streams as usize {
            self.rst_frame(id, REFUSED_STREAM);
            return;
        }
        if check_request(&fields, self.local.enable_connect_protocol).is_err() {
            self.rst_frame(id, PROTOCOL_ERROR);
            return;
        }
        let mut s = self.new_stream(false);
        s.got_headers = true;
        self.streams.insert(id, s);
        self.events.push(Event::Headers {
            id,
            fields,
            end,
            kind: Kind::Request,
        });
        if end {
            self.remote_ended(id);
        }
    }

    fn on_rst(&mut self, id: u32, p: &[u8]) {
        if id == 0 {
            self.conn_error(PROTOCOL_ERROR, "RST_STREAM on stream 0");
            return;
        }
        if p.len() != 4 {
            self.conn_error(FRAME_SIZE_ERROR, "bad RST_STREAM length");
            return;
        }
        if self.is_idle(id) {
            self.conn_error(PROTOCOL_ERROR, "RST_STREAM on an idle stream");
            return;
        }
        let code = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
        if self.streams.remove(&id).is_some() {
            self.events.push(Event::Close {
                id,
                code,
                remote: true,
            });
            self.open_waiting();
        }
    }

    fn on_settings(&mut self, flags: u8, id: u32, p: &[u8]) {
        if id != 0 {
            self.conn_error(PROTOCOL_ERROR, "SETTINGS on a stream");
            return;
        }
        if flags & ACK != 0 {
            if !p.is_empty() {
                self.conn_error(FRAME_SIZE_ERROR, "SETTINGS ACK with a payload");
                return;
            }
            let Some(s) = self.pending_local.pop_front() else {
                self.conn_error(PROTOCOL_ERROR, "unexpected SETTINGS ACK");
                return;
            };
            let delta =
                i64::from(s.initial_window_size) - i64::from(self.local.initial_window_size);
            self.local = s;
            self.decoder.set_limit(s.header_table_size as usize);
            if delta != 0 {
                for st in self.streams.values_mut() {
                    st.recv_window += delta;
                }
            }
            self.events.push(Event::SettingsAck);
            return;
        }
        if !p.len().is_multiple_of(6) {
            self.conn_error(FRAME_SIZE_ERROR, "bad SETTINGS length");
            return;
        }
        let old = self.remote;
        let mut new = old;
        for c in p.chunks(6) {
            let pid = u16::from_be_bytes([c[0], c[1]]);
            let v = u32::from_be_bytes([c[2], c[3], c[4], c[5]]);
            if let Err(code) = new.apply(pid, v) {
                self.conn_error(code, "bad SETTINGS value");
                return;
            }
        }
        self.remote = new;
        if new.header_table_size != old.header_table_size {
            self.encoder.set_peer_limit(new.header_table_size as usize);
        }
        let delta = i64::from(new.initial_window_size) - i64::from(old.initial_window_size);
        if delta != 0 {
            for st in self.streams.values_mut() {
                st.send_window += delta;
                if st.send_window > MAX_WINDOW {
                    self.conn_error(FLOW_CONTROL_ERROR, "a stream window overflowed");
                    return;
                }
            }
        }
        self.frame(SETTINGS, ACK, 0, &[]);
        self.events.push(Event::Settings);
        self.open_waiting();
    }

    fn on_goaway(&mut self, id: u32, p: &[u8]) {
        if id != 0 {
            self.conn_error(PROTOCOL_ERROR, "GOAWAY on a stream");
            return;
        }
        if p.len() < 8 {
            self.conn_error(FRAME_SIZE_ERROR, "GOAWAY too short");
            return;
        }
        let last = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & MAX_STREAM_ID;
        let code = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
        self.goaway_received = Some(last);
        self.events.push(Event::Goaway {
            code,
            last,
            data: p[8..].to_vec(),
        });
        // Our streams past `last` were never processed: refused.
        let refused: Vec<u32> = self
            .streams
            .iter()
            .filter(|(sid, s)| s.local && **sid > last)
            .map(|(sid, _)| *sid)
            .collect();
        for sid in refused {
            self.streams.remove(&sid);
            self.waiting.retain(|w| *w != sid);
            self.events.push(Event::Close {
                id: sid,
                code: REFUSED_STREAM,
                remote: true,
            });
        }
    }

    fn on_window_update(&mut self, id: u32, p: &[u8]) {
        if p.len() != 4 {
            self.conn_error(FRAME_SIZE_ERROR, "bad WINDOW_UPDATE length");
            return;
        }
        let n = i64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & MAX_STREAM_ID);
        if id == 0 {
            if n == 0 {
                self.conn_error(PROTOCOL_ERROR, "zero WINDOW_UPDATE");
                return;
            }
            self.conn_send_window += n;
            if self.conn_send_window > MAX_WINDOW {
                self.conn_error(FLOW_CONTROL_ERROR, "the connection window overflowed");
                return;
            }
        } else {
            let Some(s) = self.streams.get_mut(&id) else {
                if self.is_idle(id) {
                    self.conn_error(PROTOCOL_ERROR, "WINDOW_UPDATE on an idle stream");
                }
                return;
            };
            if n == 0 {
                self.reset(id, PROTOCOL_ERROR);
                return;
            }
            s.send_window += n;
            if s.send_window > MAX_WINDOW {
                self.reset(id, FLOW_CONTROL_ERROR);
                return;
            }
        }
        self.flush();
    }
}

fn is_connection_header(name: &[u8]) -> bool {
    matches!(
        name,
        b"connection" | b"keep-alive" | b"proxy-connection" | b"transfer-encoding" | b"upgrade"
    )
}

/// The checks every received field gets: a lowercase, non-empty name, no
/// connection-specific header, `te` only as `trailers`.
fn check_regular(f: &Field) -> Result<(), ()> {
    if f.name.is_empty() || f.name.iter().any(u8::is_ascii_uppercase) {
        return Err(());
    }
    if is_connection_header(&f.name) || (f.name == b"te" && f.value != b"trailers") {
        return Err(());
    }
    if f.value.iter().any(|&b| b == 0 || b == b'\r' || b == b'\n') {
        return Err(());
    }
    Ok(())
}

/// RFC 9113 §8.3.1: the request pseudo-headers, each at most once and
/// before the regular fields.
fn check_request(fields: &[Field], connect_protocol: bool) -> Result<(), ()> {
    let mut seen = [false; 5];
    let mut regular = false;
    let mut connect = false;
    for f in fields {
        check_regular(f)?;
        if f.name[0] == b':' {
            if regular {
                return Err(());
            }
            let i = match f.name.as_slice() {
                b":method" => {
                    connect = f.value == b"CONNECT";
                    0
                }
                b":scheme" => 1,
                b":path" => {
                    if f.value.is_empty() {
                        return Err(());
                    }
                    2
                }
                b":authority" => 3,
                b":protocol" if connect_protocol => 4,
                _ => return Err(()),
            };
            if seen[i] {
                return Err(());
            }
            seen[i] = true;
        } else {
            regular = true;
        }
    }
    if !seen[0] {
        return Err(());
    }
    if connect && !seen[4] {
        // CONNECT: :authority only.
        if !seen[3] || seen[1] || seen[2] {
            return Err(());
        }
    } else if !seen[1] || !seen[2] {
        return Err(());
    }
    Ok(())
}

/// A response block: `:status` (three digits) and regular fields; a 1xx
/// is informational and may not end the stream.
fn check_response(fields: &[Field], end: bool) -> Result<Kind, ()> {
    let mut status: Option<&[u8]> = None;
    let mut regular = false;
    for f in fields {
        check_regular(f)?;
        if f.name[0] == b':' {
            if regular || f.name != b":status" || status.is_some() {
                return Err(());
            }
            status = Some(&f.value);
        } else {
            regular = true;
        }
    }
    let s = status.ok_or(())?;
    if s.len() != 3 || !s.iter().all(u8::is_ascii_digit) {
        return Err(());
    }
    if s[0] == b'1' {
        if end || s == b"101" {
            return Err(());
        }
        return Ok(Kind::Informational);
    }
    Ok(Kind::Response)
}

fn check_trailers(fields: &[Field]) -> Result<(), ()> {
    for f in fields {
        check_regular(f)?;
        if f.name[0] == b':' {
            return Err(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn field(n: &str, v: &str) -> OutField {
        OutField {
            name: n.as_bytes().to_vec(),
            value: v.as_bytes().to_vec(),
            sensitive: false,
        }
    }

    fn get() -> Vec<OutField> {
        vec![
            field(":method", "GET"),
            field(":scheme", "http"),
            field(":path", "/"),
            field(":authority", "x"),
        ]
    }

    /// Moves everything each side wrote to the other until both are quiet.
    fn pump(c: &mut Session, s: &mut Session) {
        loop {
            let a = c.take_output();
            let b = s.take_output();
            if a.is_empty() && b.is_empty() {
                break;
            }
            s.receive(&a);
            c.receive(&b);
        }
    }

    fn pair() -> (Session, Session) {
        let mut c = Session::new(false, Settings::default());
        let mut s = Session::new(true, Settings::default());
        pump(&mut c, &mut s);
        assert_eq!(c.take_events(), vec![Event::Settings, Event::SettingsAck]);
        assert_eq!(s.take_events(), vec![Event::Settings, Event::SettingsAck]);
        (c, s)
    }

    fn names(fields: &[Field]) -> Vec<(&[u8], &[u8])> {
        fields
            .iter()
            .map(|f| (f.name.as_slice(), f.value.as_slice()))
            .collect()
    }

    #[test]
    fn request_response_round_trip() {
        let (mut c, mut s) = pair();
        let id = c.request(get(), true).expect("opens");
        assert_eq!(id, 1);
        pump(&mut c, &mut s);
        let ev = s.take_events();
        let Event::Headers {
            id: 1,
            fields,
            end: true,
            kind: Kind::Request,
        } = &ev[0]
        else {
            panic!("{ev:?}")
        };
        assert_eq!(names(fields)[0], (&b":method"[..], &b"GET"[..]));
        assert!(s.send_headers(1, vec![field(":status", "200")], false));
        assert_eq!(s.send_data(1, b"hello".to_vec(), true), Some(true));
        pump(&mut c, &mut s);
        assert_eq!(
            s.take_events(),
            vec![Event::Close {
                id: 1,
                code: 0,
                remote: false
            }]
        );
        let ev = c.take_events();
        assert!(matches!(
            ev[0],
            Event::Headers {
                id: 1,
                kind: Kind::Response,
                end: false,
                ..
            }
        ));
        assert_eq!(
            ev[1..],
            [
                Event::Data {
                    id: 1,
                    data: b"hello".to_vec(),
                    end: true
                },
                Event::Close {
                    id: 1,
                    code: 0,
                    remote: false
                }
            ]
        );
        assert_eq!(c.stream_count(), 0);
        assert_eq!(s.stream_count(), 0);
    }

    #[test]
    fn flow_control_holds_data_until_window_updates() {
        let (mut c, mut s) = pair();
        let id = c.request(get(), false).expect("opens");
        let big = vec![7u8; 200_000];
        assert_eq!(c.send_data(id, big.clone(), true), Some(false));
        // Only the initial 65535-byte windows' worth goes out at first.
        let first = c.take_output();
        assert!(first.len() < 70_000, "{}", first.len());
        s.receive(&first);
        let mut got = Vec::new();
        let mut ended = false;
        let mut drained = false;
        for _ in 0..100 {
            for e in s.take_events() {
                if let Event::Data { data, end, .. } = e {
                    got.extend_from_slice(&data);
                    ended |= end;
                }
            }
            drained |= c
                .take_events()
                .iter()
                .any(|e| matches!(e, Event::Drain { .. }));
            let a = s.take_output();
            c.receive(&a);
            let b = c.take_output();
            if a.is_empty() && b.is_empty() {
                break;
            }
            s.receive(&b);
        }
        assert!(ended && drained);
        assert_eq!(got, big);
    }

    #[test]
    fn concurrency_limit_queues_requests() {
        let mut c = Session::new(false, Settings::default());
        let mut s = Session::new(
            true,
            Settings {
                max_concurrent_streams: 1,
                ..Settings::default()
            },
        );
        pump(&mut c, &mut s);
        c.take_events();
        s.take_events();
        let a = c.request(get(), true).expect("opens");
        let b = c.request(get(), true).expect("queued");
        pump(&mut c, &mut s);
        let ev = s.take_events();
        assert_eq!(ev.len(), 1);
        s.send_headers(a, vec![field(":status", "204")], true);
        pump(&mut c, &mut s);
        let ev = s.take_events();
        assert!(matches!(ev[1], Event::Headers { id, .. } if id == b));
    }

    #[test]
    fn trailers_follow_queued_data() {
        let (mut c, mut s) = pair();
        let id = c.request(get(), true).expect("opens");
        pump(&mut c, &mut s);
        s.take_events();
        s.send_headers(id, vec![field(":status", "200")], false);
        s.send_data(id, b"x".to_vec(), false);
        assert!(s.send_trailers(id, vec![field("x-t", "1")]));
        pump(&mut c, &mut s);
        let ev = c.take_events();
        assert!(
            matches!(&ev[2], Event::Headers { kind: Kind::Trailers, end: true, fields, .. } if names(fields) == [(&b"x-t"[..], &b"1"[..])])
        );
    }

    #[test]
    fn errors_ping_goaway_and_rst() {
        let (mut c, mut s) = pair();
        c.ping(*b"12345678");
        pump(&mut c, &mut s);
        assert_eq!(
            s.take_events(),
            vec![Event::Ping {
                payload: *b"12345678",
                ack: false
            }]
        );
        assert_eq!(
            c.take_events(),
            vec![Event::Ping {
                payload: *b"12345678",
                ack: true
            }]
        );
        // A request without :path is refused with PROTOCOL_ERROR.
        let id = c
            .request(
                vec![field(":method", "GET"), field(":scheme", "http")],
                true,
            )
            .expect("opens");
        pump(&mut c, &mut s);
        assert!(s.take_events().is_empty());
        assert_eq!(
            c.take_events(),
            vec![Event::Close {
                id,
                code: PROTOCOL_ERROR,
                remote: true
            }]
        );
        // RST from the client.
        let id = c.request(get(), false).expect("opens");
        c.rst(id, CANCEL);
        pump(&mut c, &mut s);
        let ev = s.take_events();
        assert_eq!(
            ev[1],
            Event::Close {
                id,
                code: CANCEL,
                remote: true
            }
        );
        c.take_events();
        // GOAWAY refuses streams past its last id.
        let id = c.request(get(), false).expect("opens");
        s.goaway(NO_ERROR, Some(0), b"bye");
        pump(&mut c, &mut s);
        let ev = c.take_events();
        assert_eq!(
            ev,
            vec![
                Event::Goaway {
                    code: 0,
                    last: 0,
                    data: b"bye".to_vec()
                },
                Event::Close {
                    id,
                    code: REFUSED_STREAM,
                    remote: true
                }
            ]
        );
        assert_eq!(c.request(get(), true), Err("goaway"));
        // Garbage is a connection error.
        let mut s2 = Session::new(true, Settings::default());
        s2.receive(b"GET / HTTP/1.1\r\n\r\n");
        assert!(matches!(
            s2.take_events()[0],
            Event::Error {
                code: PROTOCOL_ERROR,
                ..
            }
        ));
        assert!(s2.is_dead());
    }

    #[test]
    fn padding_priority_and_continuation_are_parsed() {
        let mut s = Session::new(true, Settings::default());
        let mut enc = Encoder::new(4096);
        let mut block = Vec::new();
        let f = get();
        enc.encode(
            f.iter()
                .map(|f| (f.name.as_slice(), f.value.as_slice(), false)),
            &mut block,
        );
        let mut wire = PREFACE.to_vec();
        wire.extend_from_slice(&[0, 0, 0, SETTINGS, 0, 0, 0, 0, 0]);
        // HEADERS: PADDED | PRIORITY, the block split in two with a CONTINUATION.
        let (a, b) = block.split_at(3);
        let mut p = vec![2u8, 0, 0, 0, 0, 16];
        p.extend_from_slice(a);
        p.extend_from_slice(&[0, 0]);
        wire.extend_from_slice(&(p.len() as u32).to_be_bytes()[1..]);
        wire.extend_from_slice(&[HEADERS, PADDED | PRIORITY_FLAG, 0, 0, 0, 1]);
        wire.extend_from_slice(&p);
        wire.extend_from_slice(&(b.len() as u32).to_be_bytes()[1..]);
        wire.extend_from_slice(&[CONTINUATION, END_HEADERS, 0, 0, 0, 1]);
        wire.extend_from_slice(b);
        // A PRIORITY frame, then padded DATA ending the stream.
        wire.extend_from_slice(&[0, 0, 5, PRIORITY, 0, 0, 0, 0, 1, 0, 0, 0, 0, 9]);
        wire.extend_from_slice(&[
            0,
            0,
            4,
            DATA,
            PADDED | END_STREAM,
            0,
            0,
            0,
            1,
            1,
            b'h',
            b'i',
            0,
        ]);
        // Fed one byte at a time.
        for byte in wire {
            s.receive(&[byte]);
        }
        let ev = s.take_events();
        assert_eq!(ev.len(), 3, "{ev:?}");
        assert!(matches!(
            ev[1],
            Event::Headers {
                id: 1,
                end: false,
                ..
            }
        ));
        assert_eq!(
            ev[2],
            Event::Data {
                id: 1,
                data: b"hi".to_vec(),
                end: true
            }
        );
    }
}
