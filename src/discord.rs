// Micro Music Room v2. Copyright (C) 2026 Marko Idžan. Licensed under GPL-3.0-or-later.
// Rewritten in Rust from Micro Music Room (WPF) 1.0.3. Modified December 7, 2026.

//! Optional "Listening to ..." on your Discord profile (Rich Presence).
//!
//! Discord's desktop app listens on a local named pipe. This talks to it directly, so nothing
//! about the song goes anywhere except to your own Discord app on the same PC, which shows it on
//! your profile. The switch is off by default. Cover art is not sent: Discord only shows pictures
//! from a web address, and this app never uploads anything.
//!
//! Protocol, as Discord documents it for Rich Presence over IPC: every message is a frame of a
//! 4-byte little-endian opcode, a 4-byte little-endian length and that many bytes of JSON. The
//! handshake (opcode 0) names the application; afterwards `SET_ACTIVITY` commands (opcode 1) set
//! or clear the profile entry.

use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The Discord application ("Micro Music Room") whose name shows on the profile. A public
/// number, not a secret (created at discord.com/developers).
pub const APPLICATION_ID: &str = "1579585644060090400";
/// Art asset key (uploaded in the Discord developer portal) for the large picture.
const LARGE_IMAGE: &str = "logo";

/// What the profile should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Unix seconds the song started (now minus the position), and when it ends if the length is known.
    pub start: i64,
    pub end: Option<i64>,
}

impl Shown {
    pub fn new(
        title: &str,
        artist: &str,
        album: &str,
        position: Duration,
        length: Option<Duration>,
    ) -> Self {
        let now = unix_now();
        let start = now - position.as_secs() as i64;
        Self {
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            start,
            end: length.map(|l| start + l.as_secs() as i64),
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Where the app sends "what is playing". `None` clears the profile entry.
pub trait Presence {
    fn update(&self, shown: Option<Shown>);
    /// One line for the About box.
    fn status(&self) -> String;
}

// ---- frames and payloads (pure) ------------------------------------------------------------

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
/// A reply is a few hundred bytes; refuse anything absurd rather than allocate for it.
const MAX_FRAME: usize = 64 * 1024;

pub fn encode_frame(opcode: u32, payload: &Value) -> Vec<u8> {
    let body = payload.to_string().into_bytes();
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend(opcode.to_le_bytes());
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

pub fn read_frame(from: &mut impl Read) -> io::Result<(u32, Value)> {
    let mut head = [0u8; 8];
    from.read_exact(&mut head)?;
    let opcode = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::other("Discord sent an oversized reply"));
    }
    let mut body = vec![0u8; len];
    from.read_exact(&mut body)?;
    let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Ok((opcode, value))
}

/// Discord wants 2 to 128 characters in text fields.
fn clean(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut s: String = text.chars().take(128).collect();
    if s.chars().count() < 2 {
        s.push('\u{00A0}');
    }
    Some(s)
}

pub fn activity_json(shown: &Shown) -> Value {
    let mut activity = serde_json::Map::new();
    activity.insert("type".into(), json!(2)); // "Listening to"
    if let Some(title) = clean(&shown.title) {
        activity.insert("details".into(), json!(title));
    }
    if let Some(artist) = clean(&shown.artist) {
        activity.insert("state".into(), json!(artist));
    }
    let mut timestamps = serde_json::Map::new();
    timestamps.insert("start".into(), json!(shown.start));
    if let Some(end) = shown.end {
        timestamps.insert("end".into(), json!(end));
    }
    activity.insert("timestamps".into(), Value::Object(timestamps));
    let mut assets = serde_json::Map::new();
    assets.insert("large_image".into(), json!(LARGE_IMAGE));
    if let Some(album) = clean(&shown.album) {
        assets.insert("large_text".into(), json!(album));
    }
    activity.insert("assets".into(), Value::Object(assets));
    Value::Object(activity)
}

pub fn set_activity_frame(pid: u32, shown: Option<&Shown>, nonce: u64) -> Vec<u8> {
    let activity = shown.map_or(Value::Null, activity_json);
    encode_frame(
        OP_FRAME,
        &json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": pid, "activity": activity },
            "nonce": nonce.to_string(),
        }),
    )
}

pub fn handshake_frame(application_id: &str) -> Vec<u8> {
    encode_frame(
        OP_HANDSHAKE,
        &json!({ "v": 1, "client_id": application_id }),
    )
}

// ---- the connection ------------------------------------------------------------------------

pub trait Transport: Read + Write + Send {}
impl<T: Read + Write + Send> Transport for T {}

type Connector = Box<dyn FnMut() -> io::Result<Box<dyn Transport>> + Send>;

/// Say hello and wait for Discord's READY.
fn handshake(conn: &mut dyn Transport, application_id: &str) -> io::Result<()> {
    conn.write_all(&handshake_frame(application_id))?;
    let (_, reply) = read_frame(&mut Box::new(conn))?;
    if reply.get("evt").and_then(Value::as_str) == Some("READY") {
        Ok(())
    } else {
        let why = reply
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Discord did not accept the application ID");
        Err(io::Error::other(why.to_owned()))
    }
}

fn send(conn: &mut dyn Transport, shown: Option<&Shown>, nonce: u64) -> io::Result<()> {
    conn.write_all(&set_activity_frame(std::process::id(), shown, nonce))?;
    let (_, reply) = read_frame(&mut Box::new(conn))?;
    if reply.get("evt").and_then(Value::as_str) == Some("ERROR") {
        let why = reply
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Discord refused the update");
        return Err(io::Error::other(why.to_owned()));
    }
    Ok(())
}

enum Message {
    Set(Option<Shown>),
    Quit,
}

/// Discord allows only a handful of updates every few seconds.
const MIN_GAP: Duration = Duration::from_secs(4);
const RETRY_GAP: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(500);

struct Worker {
    application_id: String,
    connect: Connector,
    status: Arc<Mutex<String>>,
}

impl Worker {
    fn say(&self, text: &str) {
        if let Ok(mut s) = self.status.lock() {
            *s = text.to_owned();
        }
    }

    fn run(mut self, rx: mpsc::Receiver<Message>) {
        let mut conn: Option<Box<dyn Transport>> = None;
        let mut latest: Option<Shown> = None;
        let mut dirty = false;
        let mut last_attempt: Option<Instant> = None;
        let mut last_send: Option<Instant> = None;
        let mut nonce = 0u64;
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Message::Set(s)) => {
                    latest = s;
                    dirty = true;
                }
                Ok(Message::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(c) = conn.as_mut() {
                        nonce += 1;
                        let _ = send(c.as_mut(), None, nonce);
                    }
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if conn.is_none() && last_attempt.is_none_or(|t| t.elapsed() >= RETRY_GAP) {
                last_attempt = Some(Instant::now());
                match (self.connect)() {
                    Ok(mut c) => match handshake(c.as_mut(), &self.application_id) {
                        Ok(()) => {
                            self.say("Connected to Discord.");
                            conn = Some(c);
                            dirty = true; // show what is playing right away
                        }
                        Err(e) => self.say(&format!("Discord refused the connection: {e}")),
                    },
                    Err(e) => self.say(&format!("Waiting for the Discord app ({e}).")),
                }
            }
            if dirty
                && let Some(c) = conn.as_mut()
                && last_send.is_none_or(|t| t.elapsed() >= MIN_GAP)
            {
                nonce += 1;
                match send(c.as_mut(), latest.as_ref(), nonce) {
                    Ok(()) => {
                        dirty = false;
                        last_send = Some(Instant::now());
                    }
                    Err(e) => {
                        self.say(&format!("Lost the connection to Discord ({e}); retrying."));
                        conn = None;
                        last_attempt = None;
                    }
                }
            }
        }
    }
}

/// The real thing: a background thread that keeps a connection to Discord and shows the latest song.
pub struct DiscordLink {
    tx: mpsc::Sender<Message>,
    status: Arc<Mutex<String>>,
}

impl DiscordLink {
    fn start(application_id: &str, connect: Connector) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new("Starting...".to_owned()));
        let worker = Worker {
            application_id: application_id.to_owned(),
            connect,
            status: status.clone(),
        };
        thread::Builder::new()
            .name("discord-presence".into())
            .spawn(move || worker.run(rx))
            .ok();
        Self { tx, status }
    }
}

impl Presence for DiscordLink {
    fn update(&self, shown: Option<Shown>) {
        let _ = self.tx.send(Message::Set(shown));
    }

    fn status(&self) -> String {
        self.status
            .lock()
            .map_or_else(|_| String::new(), |s| s.clone())
    }
}

impl Drop for DiscordLink {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::Quit);
    }
}

/// Opens Discord's named pipe (it is one of ten, discord-ipc-0 to 9).
fn pipe_connector() -> Connector {
    Box::new(|| {
        #[cfg(windows)]
        {
            let mut last = io::Error::other("no Discord pipe");
            for n in 0..10 {
                let path = format!(r"\\.\pipe\discord-ipc-{n}");
                match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                {
                    Ok(file) => return Ok(Box::new(file) as Box<dyn Transport>),
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
        #[cfg(not(windows))]
        Err(io::Error::other("this version supports Windows only"))
    })
}

/// Start showing the song on Discord.
pub fn connect(application_id: &str) -> Box<dyn Presence> {
    Box::new(DiscordLink::start(application_id, pipe_connector()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, io::Cursor};

    #[test]
    fn frames_round_trip_with_little_endian_header() {
        let bytes = encode_frame(1, &json!({"a": 1}));
        assert_eq!(&bytes[..4], &1u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &7u32.to_le_bytes(), "{{\"a\":1}} is 7 bytes");
        let (op, value) = read_frame(&mut Cursor::new(bytes)).unwrap();
        assert_eq!((op, value), (1, json!({"a": 1})));
    }

    #[test]
    fn an_oversized_reply_is_refused() {
        let mut bytes = 1u32.to_le_bytes().to_vec();
        bytes.extend(u32::MAX.to_le_bytes());
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());
    }

    #[test]
    fn handshake_names_the_application() {
        let (op, v) = read_frame(&mut Cursor::new(handshake_frame("123"))).unwrap();
        assert_eq!(op, 0);
        assert_eq!(v, json!({"v": 1, "client_id": "123"}));
    }

    #[test]
    fn activity_shows_title_artist_album_and_a_progress_bar() {
        let shown = Shown {
            title: "Vibe Code Oh Yeah".into(),
            artist: "CroDesign".into(),
            album: "Singles".into(),
            start: 1000,
            end: Some(1200),
        };
        let a = activity_json(&shown);
        assert_eq!(a["type"], 2);
        assert_eq!(a["details"], "Vibe Code Oh Yeah");
        assert_eq!(a["state"], "CroDesign");
        assert_eq!(a["timestamps"], json!({"start": 1000, "end": 1200}));
        assert_eq!(a["assets"]["large_text"], "Singles");
        assert_eq!(a["assets"]["large_image"], LARGE_IMAGE);
    }

    #[test]
    fn text_is_trimmed_capped_and_never_too_short() {
        assert_eq!(clean("   "), None);
        assert_eq!(clean("a").unwrap().chars().count(), 2);
        assert_eq!(clean(&"x".repeat(300)).unwrap().chars().count(), 128);
        let shown = Shown {
            title: "T".into(),
            artist: String::new(),
            album: String::new(),
            start: 1,
            end: None,
        };
        let a = activity_json(&shown);
        assert!(a.get("state").is_none(), "no artist, no state line");
        assert!(
            a["timestamps"].get("end").is_none(),
            "unknown length, no end"
        );
        assert!(a["assets"].get("large_text").is_none());
    }

    #[test]
    fn positions_become_start_and_end_times() {
        let s = Shown::new(
            "t",
            "a",
            "",
            Duration::from_secs(30),
            Some(Duration::from_secs(200)),
        );
        assert_eq!(s.end, Some(s.start + 200));
        assert!((unix_now() - (s.start + 30)).abs() <= 1);
        assert_eq!(Shown::new("t", "a", "", Duration::ZERO, None).end, None);
    }

    #[test]
    fn clearing_sends_a_null_activity() {
        let (_, v) = read_frame(&mut Cursor::new(set_activity_frame(7, None, 3))).unwrap();
        assert_eq!(v["cmd"], "SET_ACTIVITY");
        assert_eq!(v["args"]["pid"], 7);
        assert!(v["args"]["activity"].is_null());
        assert_eq!(v["nonce"], "3");
    }

    /// A pretend Discord: replies from a queue and records what it was sent.
    struct Fake {
        replies: Cursor<Vec<u8>>,
        sent: Arc<Mutex<Vec<u8>>>,
    }
    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.replies.read(buf)
        }
    }
    impl Write for Fake {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.sent.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn fake(replies: &[Value]) -> (Fake, Arc<Mutex<Vec<u8>>>) {
        let mut bytes = Vec::new();
        for r in replies {
            bytes.extend(encode_frame(1, r));
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        (
            Fake {
                replies: Cursor::new(bytes),
                sent: sent.clone(),
            },
            sent,
        )
    }

    fn frames(bytes: &[u8]) -> Vec<(u32, Value)> {
        let mut cursor = Cursor::new(bytes.to_vec());
        let mut out = Vec::new();
        while let Ok(f) = read_frame(&mut cursor) {
            out.push(f);
        }
        out
    }

    #[test]
    fn handshake_accepts_ready_and_reports_a_refusal() {
        let (mut ok, _) = fake(&[json!({"cmd": "DISPATCH", "evt": "READY"})]);
        assert!(handshake(&mut ok, "1").is_ok());
        let (mut bad, _) =
            fake(&[json!({"evt": "ERROR", "data": {"message": "Invalid Client ID"}})]);
        let e = handshake(&mut bad, "1").unwrap_err();
        assert!(e.to_string().contains("Invalid Client ID"), "{e}");
    }

    #[test]
    fn a_refused_update_is_an_error_with_discords_reason() {
        let (mut c, sent) = fake(&[json!({"evt": "ERROR", "data": {"message": "bad"}})]);
        assert!(send(&mut c, None, 1).is_err());
        assert_eq!(frames(&sent.lock().unwrap())[0].1["cmd"], "SET_ACTIVITY");
    }

    #[test]
    fn the_worker_connects_shows_the_latest_song_and_clears_on_quit() {
        let ready = json!({"evt": "READY"});
        let ok = json!({"cmd": "SET_ACTIVITY", "evt": null});
        let (conn, sent) = fake(&[ready, ok.clone(), ok]);
        let mut slot = VecDeque::from([Box::new(conn) as Box<dyn Transport>]);
        let status = Arc::new(Mutex::new(String::new()));
        let worker = Worker {
            application_id: "42".into(),
            connect: Box::new(move || slot.pop_front().ok_or_else(|| io::Error::other("none"))),
            status: status.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || worker.run(rx));
        let song = Shown::new(
            "Song",
            "Me",
            "",
            Duration::ZERO,
            Some(Duration::from_secs(10)),
        );
        tx.send(Message::Set(Some(song))).unwrap();
        thread::sleep(Duration::from_millis(900));
        tx.send(Message::Quit).unwrap();
        handle.join().unwrap();

        let sent = frames(&sent.lock().unwrap());
        assert_eq!(sent[0].0, 0, "handshake first");
        assert_eq!(sent[0].1["client_id"], "42");
        assert_eq!(sent[1].1["args"]["activity"]["details"], "Song");
        assert!(
            sent[2].1["args"]["activity"].is_null(),
            "cleared when closing"
        );
        assert_eq!(*status.lock().unwrap(), "Connected to Discord.");
    }

    #[test]
    fn without_discord_running_the_status_says_so() {
        let status = Arc::new(Mutex::new(String::new()));
        let worker = Worker {
            application_id: "42".into(),
            connect: Box::new(|| Err(io::Error::other("no pipe"))),
            status: status.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || worker.run(rx));
        thread::sleep(Duration::from_millis(700));
        tx.send(Message::Quit).unwrap();
        handle.join().unwrap();
        assert!(
            status
                .lock()
                .unwrap()
                .starts_with("Waiting for the Discord app")
        );
    }
}
