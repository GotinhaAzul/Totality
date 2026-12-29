//! Negotiation, bounded input, credit-based rendering and tty ownership.
use super::*;
use nix::poll::{PollFd, PollFlags, poll};
use std::borrow::Borrow;
use std::collections::HashSet;
use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

pub(super) const SF: &str = "totality";
#[derive(Debug)]
pub(super) struct Caps {
    pub kinds: HashSet<String>,
    pub features: HashSet<String>,
    pub cols: u16,
    pub cell_width: f64,
    pub reduce: bool,
    pub limit: usize,
    pub credits: u64,
    /// Counts host changes, so cached nodes built for older ones are dropped.
    pub revision: u64,
}
fn strings(v: &Value) -> HashSet<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}
fn reduce_motion(host: bool) -> bool {
    host || std::env::var_os("TOTALITY_REDUCED_MOTION").is_some_and(|value| value == "1")
}
impl Caps {
    pub fn compact(&self) -> bool {
        f64::from(self.cols) * self.cell_width <= 600.0
    }
    pub fn layout_mark(&self) -> &'static str {
        if self.compact() { "compact" } else { "regular" }
    }

    fn from(v: &Value) -> Option<Self> {
        if v["r"] != "hello" || v["v"] != 1 || v["term"] != "tern" {
            return None;
        }
        let c = Self {
            kinds: strings(&v["kinds"]),
            features: strings(&v["features"]),
            cols: v["cols"].as_u64().unwrap_or(80).clamp(20, 240) as u16,
            cell_width: v["cell"]["w"].as_f64().unwrap_or(8.0).clamp(1.0, 64.0),
            reduce: reduce_motion(v["reduceMotion"].as_bool().unwrap_or(false)),
            limit: v["apc"].as_u64().unwrap_or(65536).min(65536) as usize,
            credits: v["credits"].as_u64().unwrap_or(2).min(8),
            revision: 0,
        };
        (c.valid() && c.limit >= 512 && c.credits > 0).then_some(c)
    }
    pub fn valid(&self) -> bool {
        self.features.contains("dock")
            && ["col", "text", "editor", "button"]
                .iter()
                .all(|k| self.kinds.contains(*k))
    }
    pub fn update(&mut self, e: &Value) {
        self.revision += 1;
        match e["ev"].as_str() {
            Some("resize") => {
                if let Some(px) = e["cell"]["w"].as_f64() {
                    self.cell_width = px.clamp(1.0, 64.0);
                }
                if let Some(n) = e["cols"].as_u64() {
                    self.cols = n.clamp(20, 240) as u16
                }
            }
            Some("motion") => {
                if let Some(v) = e["reduce"].as_bool().or(e["reduceMotion"].as_bool()) {
                    self.reduce = reduce_motion(v)
                }
            }
            Some("features") => {
                if e["features"].is_array() {
                    self.features = strings(&e["features"])
                }
                if e["kinds"].is_array() {
                    self.kinds = strings(&e["kinds"])
                }
            }
            _ => {}
        }
    }
}
pub(super) fn read(dec: &mut input::Decoder, wait: u16) -> Result<()> {
    let stdin = std::io::stdin();
    let mut fd = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
    match poll(&mut fd[..], wait) {
        Ok(0) | Err(nix::errno::Errno::EINTR) => {
            dec.idle();
            return Ok(());
        }
        Err(e) => return Err(e.into()),
        _ => {}
    }
    let mut b = [0; 16384];
    let n = stdin.lock().read(&mut b)?;
    if n == 0 {
        bail!("terminal input closed")
    }
    dec.feed(&b[..n])
}
/// Wakes the event loop the moment the terminal has input, instead of on the
/// next tick of a timer. It only polls: the loop still does every read, so
/// stdin can change hands as soon as this is dropped.
pub(super) struct Watch {
    ready: tokio::sync::mpsc::Receiver<()>,
    resume: std::sync::mpsc::Sender<()>,
    stop: Option<UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Watch {
    pub fn new() -> Result<Self> {
        let (stop, stopped) = UnixStream::pair()?;
        let (tx, ready) = tokio::sync::mpsc::channel(1);
        let (resume, resumed) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("tern-input".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                loop {
                    let mut fds = [
                        PollFd::new(stdin.as_fd(), PollFlags::POLLIN),
                        PollFd::new(stopped.as_fd(), PollFlags::POLLIN),
                    ];
                    match poll(&mut fds[..], nix::poll::PollTimeout::NONE) {
                        Err(nix::errno::Errno::EINTR) => continue,
                        // The loop's own read reports a broken terminal.
                        Err(_) => {}
                        Ok(_) if fds[1].any() != Some(false) => return,
                        Ok(_) => {}
                    }
                    // Wait for the read, or poll would report the same bytes.
                    if tx.blocking_send(()).is_err() || resumed.recv().is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            ready,
            resume,
            stop: Some(stop),
            thread: Some(thread),
        })
    }
    /// Cancel-safe. Call [`Watch::resume`] after reading.
    pub async fn ready(&mut self) {
        if self.ready.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }
    pub fn resume(&self) {
        let _ = self.resume.send(());
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        // Closing both ends releases the thread wherever it waits.
        self.stop = None;
        self.resume = std::sync::mpsc::channel().0;
        self.ready.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn write_frame(verb: &str, value: &Value, limit: usize, tag: u64) -> Result<()> {
    let body = serde_json::to_string(value)?;
    let mut out = std::io::stdout().lock();
    let mut offset = 0;
    while offset < body.len() {
        let mut end = (offset + limit).min(body.len());
        while !body.is_char_boundary(end) {
            end -= 1
        }
        write!(out, "\x1b_tsp;{verb}")?;
        if body.len() > limit {
            write!(out, ";c={tag}")?;
            if end < body.len() {
                write!(out, ";m=1")?
            }
        }
        write!(out, ";{}\x1b\\", &body[offset..end])?;
        offset = end;
    }
    out.flush()?;
    Ok(())
}
pub(in crate::ui::tui) struct Wire {
    pub(super) caps: Caps,
    pub(super) parser: input::Decoder,
    seq: u64,
    ack: u64,
    tag: u64,
    doc: view::Doc,
    raw: bool,
    open: bool,
}
impl Drop for Wire {
    fn drop(&mut self) {
        if self.open {
            let _ = write_frame("x", &json!({"id":SF,"keep":false}), 65536, 0);
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(b"\x1b[<u\x1b[?2004l");
            let _ = out.flush();
        }
        if self.raw {
            let _ = disable_raw_mode();
        }
    }
}
struct Raw(bool);
impl Drop for Raw {
    fn drop(&mut self) {
        if self.0 {
            let _ = disable_raw_mode();
        }
    }
}
pub(in crate::ui::tui) fn connect() -> Result<(Option<Wire>, Vec<Event>)> {
    let env = |k| std::env::var(k).unwrap_or_default();
    let mode = env("TOTALITY_UI");
    let hint = env("TERM_PROGRAM").to_lowercase();
    if mode == "classic"
        || env("TERN_TSP") == "0"
        || !env("TMUX").is_empty()
        || !env("STY").is_empty()
        || !env("ZELLIJ").is_empty()
        || !(mode == "tern" || env("TERN_TSP") == "1" || matches!(&*hint, "tern" | "stencil"))
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
    {
        return Ok((None, vec![]));
    }
    let mut raw = Raw(!crossterm::terminal::is_raw_mode_enabled()?);
    enable_raw_mode()?;
    let mut dec = input::Decoder::default();
    write_frame(
        "q",
        &json!({"q":"hello","v":[1],"app":"Totality","ver":env!("CARGO_PKG_VERSION"),"features":["edit","undo","send"]}),
        65536,
        0,
    )?;
    {
        let mut out = std::io::stdout().lock();
        out.write_all(b"\x1b[c")?;
        out.flush()?;
    }
    let mut before = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(450);
    while Instant::now() < deadline {
        read(&mut dec, 20)?;
        while let Some(event) = dec.ready.pop_front() {
            match event {
                input::Input::Hello(v) => {
                    if let Some(caps) = Caps::from(&v) {
                        for key in before.drain(..).rev() {
                            dec.ready.push_front(input::Input::Key(key))
                        }
                        let mut wire = Wire {
                            caps,
                            parser: dec,
                            seq: 0,
                            ack: 0,
                            tag: 0,
                            doc: view::Doc::default(),
                            raw: raw.0,
                            open: true,
                        };
                        raw.0 = false;
                        let mut open = json!({"id":SF,"mode":"inline","title":"Totality","role":"totality","chat":true,"listen":true});
                        if wire.caps.features.contains("font") {
                            open["font"] = json!("sans")
                        }
                        wire.send("o", &open)?;
                        {
                            let mut out = std::io::stdout().lock();
                            out.write_all(b"\x1b[?2004h\x1b[>3u")?;
                            out.flush()?;
                        }
                        if wire.caps.features.contains("styles") {
                            wire.send(
                                "s",
                                &json!({"sf":SF,"name":"totality","css":include_str!("theme.css")}),
                            )?;
                        }
                        return Ok((Some(wire), vec![]));
                    }
                }
                input::Input::Da1 => {
                    before.extend(dec.ready.into_iter().filter_map(|e| {
                        if let input::Input::Key(k) = e {
                            Some(k)
                        } else {
                            None
                        }
                    }));
                    return Ok((None, before));
                }
                input::Input::Key(k) => before.push(k),
                _ => {}
            }
        }
    }
    Ok((None, before))
}
impl Wire {
    fn send(&mut self, k: &str, v: &Value) -> Result<()> {
        self.tag += 1;
        write_frame(k, v, self.caps.limit, self.tag)
    }
    pub fn poll(&mut self) -> Result<()> {
        read(&mut self.parser, 0)
    }
    pub fn acknowledge(&mut self, e: &Value) {
        if e["sf"] == SF
            && let Some(s) = e["s"].as_u64()
            && s <= self.seq
        {
            self.ack = self.ack.max(s)
        }
    }
    pub(super) fn sequence(&self) -> u64 {
        self.seq
    }
    pub(super) fn visible(&self, frame: u64) -> bool {
        self.ack >= frame
    }
    pub fn available(&self) -> bool {
        self.seq - self.ack < self.caps.credits
    }
    pub(super) fn render(&mut self, new: view::Doc) -> Result<()> {
        if !self.available() {
            return Ok(());
        }
        let ops = changes(&self.doc, &new, self.seq == 0);
        if ops.is_empty() {
            return Ok(());
        }
        self.seq += 1;
        self.send("f", &json!({"sf":SF,"s":self.seq,"ops":ops}))?;
        self.doc = new;
        Ok(())
    }
}
/// The ops that turn `old` into `new`. `main` and `dock` live as long as the
/// surface; `layer` exists only while something floats.
fn changes(old: &view::Doc, new: &view::Doc, first: bool) -> Vec<Value> {
    let region =
        |id: &str, kids: Value| json!(["add", id, SF, null, {"id":id,"k":"col","p":{},"c":kids}]);
    let mut ops = vec![];
    if first {
        let main: Vec<&Value> = new.main.iter().map(|v| &**v).collect();
        ops.push(region("main", json!(main)));
        ops.push(region("dock", json!(new.dock)));
    } else {
        reconcile("main", &old.main, &new.main, &mut ops);
        reconcile("dock", &old.dock, &new.dock, &mut ops);
    }
    match (old.layer.is_empty(), new.layer.is_empty()) {
        (true, false) => ops.push(region("layer", json!(new.layer))),
        (false, true) => ops.push(json!(["del", "layer"])),
        _ => reconcile("layer", &old.layer, &new.layer, &mut ops),
    }
    if first || old.focus != new.focus {
        ops.push(json!(["focus", new.focus]));
    }
    ops
}
fn children(v: &Value) -> &[Value] {
    v["c"].as_array().map_or(&[], Vec::as_slice)
}
fn id(v: &Value) -> &str {
    v["id"].as_str().expect("static UI node id")
}
fn update_props(i: &str, o: &Value, n: &Value, ops: &mut Vec<Value>) {
    if o["p"] != n["p"] {
        let mut p = n["p"].as_object().cloned().unwrap_or_default();
        let oldp = o["p"].as_object();
        // The host counts an age up by itself. Sending it again restarts the
        // timer and costs a frame, so it goes out only with a new status.
        if o["p"]["age"].is_u64() && n["p"]["age"].is_u64() && o["p"]["status"] == n["p"]["status"]
        {
            p.remove("age");
        }
        p.retain(|k, v| oldp.and_then(|m| m.get(k)) != Some(v));
        for k in oldp.into_iter().flatten().map(|(k, _)| k) {
            if n["p"].get(k).is_none() {
                p.insert(k.clone(), Value::Null);
            }
        }
        if let Some(s) = p.get("text").and_then(Value::as_str)
            && let Some(prev) = o["p"]["text"].as_str()
            && let Some(rest) = s.strip_prefix(prev)
            && !rest.is_empty()
            // `append` is the streaming path: Tern parses on from the last
            // open block instead of drawing the whole reply again.
            && matches!(n["k"].as_str(), Some("text" | "md" | "code"))
            && o["p"].get("spans").is_none()
        {
            ops.push(json!(["text", i, "append", rest]));
            p.remove("text");
        }
        if !p.is_empty() {
            ops.push(json!(["set", i, p]));
        }
    }
}
// Typing and streaming normally preserve every sibling ID and kind. Walk
// that common path in O(n): no order vectors, hash tables or move searches.
// A block the view took from its cache is the same allocation, so it costs one
// pointer comparison however long its text is.
fn reconcile<T: Borrow<Value>>(parent: &str, old: &[T], new: &[T], ops: &mut Vec<Value>) {
    use std::collections::HashMap;
    let old: Vec<&Value> = old.iter().map(Borrow::borrow).collect();
    let new: Vec<&Value> = new.iter().map(Borrow::borrow).collect();
    if old.len() == new.len()
        && old
            .iter()
            .zip(&new)
            .all(|(o, n)| id(o) == id(n) && o["k"] == n["k"])
    {
        for (o, n) in old.into_iter().zip(new) {
            if std::ptr::eq(o, n) || o == n {
                continue;
            }
            let i = id(n);
            update_props(i, o, n, ops);
            reconcile(i, children(o), children(n), ops);
        }
        return;
    }
    let old_map: HashMap<_, _> = old.iter().map(|v| (id(v), *v)).collect();
    let new_map: HashMap<_, _> = new.iter().map(|v| (id(v), *v)).collect();
    for o in &old {
        if new_map.get(id(o)).is_none_or(|n| n["k"] != o["k"]) {
            ops.push(json!(["del", id(o)]));
        }
    }
    let mut next: Option<&str> = None;
    let mut order: Vec<_> = old
        .iter()
        .filter(|o| new_map.get(id(o)).is_some_and(|n| n["k"] == o["k"]))
        .map(|o| id(o))
        .collect();
    for n in new.iter().rev() {
        let i = id(n);
        if let Some(o) = old_map.get(i).filter(|v| v["k"] == n["k"]) {
            if !std::ptr::eq(*o, *n) {
                update_props(i, o, n, ops);
            }
            let at = order.iter().position(|k| *k == i).unwrap();
            if order.get(at + 1).copied() != next {
                ops.push(json!(["move", i, parent, next]));
                order.remove(at);
                let at = next
                    .and_then(|v| order.iter().position(|k| *k == v))
                    .unwrap_or(order.len());
                order.insert(at, i);
            }
            if !std::ptr::eq(*o, *n) {
                reconcile(i, children(o), children(n), ops);
            }
        } else {
            ops.push(json!(["add", i, parent, next, n]));
            let at = next
                .and_then(|v| order.iter().position(|k| *k == v))
                .unwrap_or(order.len());
            order.insert(at, i);
        }
        next = Some(i);
    }
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    fn tree(body: &str) -> Value {
        json!({"id":"main","k":"col","p":{},"c":[
            {"id":"log","k":"text","p":{"text":"Totality"}},
            {"id":"reply","k":"col","p":{"chatPart":"reply"},"c":[
                {"id":"body","k":"text","p":{"text":body}}
            ]}
        ]})
    }
    #[test]
    fn stable_transcript_stream_appends_only_the_new_suffix() {
        let a = tree("one");
        let b = tree("one two");
        let mut ops = vec![];
        reconcile(SF, &[a], std::slice::from_ref(&b), &mut ops);
        assert_eq!(ops, vec![json!(["text", "body", "append", " two"])]);
        ops.clear();
        reconcile(
            SF,
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut ops,
        );
        assert!(ops.is_empty());
    }

    #[test]
    fn streamed_markdown_appends_and_a_running_timer_is_left_alone() {
        let doc = |text: &str, age: u64, status: &str| {
            vec![
                json!({"id":"a","k":"md","p":{"text":text,"stream":true}}),
                json!({"id":"t","k":"tool","p":{"status":status,"age":age}}),
            ]
        };
        let mut ops = vec![];
        let old = doc("**one", 100, "running");
        reconcile(SF, &old, &doc("**one** two", 900, "running"), &mut ops);
        assert_eq!(ops, vec![json!(["text", "a", "append", "** two"])]);
        ops.clear();
        // Text that was rewritten, not extended, is replaced whole.
        reconcile(SF, &old, &doc("two", 900, "ask"), &mut ops);
        assert_eq!(ops[0], json!(["set", "a", {"text":"two"}]));
        assert_eq!(ops[1], json!(["set", "t", {"status":"ask","age":900}]));
    }

    #[test]
    fn a_layer_comes_and_goes_without_touching_the_other_regions() {
        let base = view::Doc::default();
        let open = view::Doc {
            layer: vec![json!({"id":"pop","k":"overlay","p":{}})],
            ..Default::default()
        };
        assert_eq!(changes(&base, &open, false)[0][1], "layer");
        assert_eq!(changes(&open, &base, false), vec![json!(["del", "layer"])]);
        assert!(changes(&open, &open, false).is_empty());
        let first = changes(&base, &base, true);
        assert_eq!([&first[0][1], &first[1][1]], ["main", "dock"]);
    }
}
