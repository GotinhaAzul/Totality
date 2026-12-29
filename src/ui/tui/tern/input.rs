//! Decode raw TSP traffic and keyboard input in order. Pasted bytes never
//! become host events, even when a paste is split at every byte boundary.
use super::*;
use std::collections::VecDeque;

#[derive(Debug)]
pub(super) enum Input {
    Key(Event),
    Host(Value),
    Hello(Value),
    Da1,
}
#[derive(Default)]
pub(super) struct Decoder {
    buf: Vec<u8>,
    pub ready: VecDeque<Input>,
    since: Option<Instant>,
}
const MAX: usize = 1024 * 1024;
const PASTE: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";
fn key(c: KeyCode, m: KeyModifiers) -> Input {
    Input::Key(Event::Key(KeyEvent::new(c, m)))
}
fn ch(b: &[u8]) -> Option<(usize, char)> {
    let n = match b[0] {
        0..=127 => 1,
        194..=223 => 2,
        224..=239 => 3,
        240..=244 => 4,
        _ => return Some((1, '�')),
    };
    let s = std::str::from_utf8(b.get(..n)?)
        .ok()
        .and_then(|s| s.chars().next())
        .unwrap_or('�');
    Some((n, s))
}
fn mods(n: u32) -> KeyModifiers {
    let mut m = KeyModifiers::NONE;
    let n = n.saturating_sub(1);
    for (bit, val) in [
        (1, KeyModifiers::SHIFT),
        (2, KeyModifiers::ALT),
        (4, KeyModifiers::CONTROL),
        (8, KeyModifiers::SUPER),
    ] {
        if n & bit != 0 {
            m |= val;
        }
    }
    m
}
fn named(n: u32) -> Option<KeyCode> {
    Some(match n {
        13 => KeyCode::Enter,
        27 => KeyCode::Esc,
        9 => KeyCode::Tab,
        127 => KeyCode::Backspace,
        57348 => KeyCode::Insert,
        57349 => KeyCode::Delete,
        57350 => KeyCode::Left,
        57351 => KeyCode::Right,
        57352 => KeyCode::Up,
        57353 => KeyCode::Down,
        57354 => KeyCode::PageUp,
        57355 => KeyCode::PageDown,
        57356 => KeyCode::Home,
        57357 => KeyCode::End,
        57344..=63743 => return None,
        _ => KeyCode::Char(char::from_u32(n)?),
    })
}
fn csi(body: &[u8], last: u8) -> Option<Input> {
    let body = std::str::from_utf8(body).ok()?;
    if last == b'c' && body.starts_with('?') {
        return Some(Input::Da1);
    }
    let mut fields = body.split(';');
    let first = fields.next().unwrap_or("");
    let mut mod_field = fields.next().unwrap_or("1").split(':');
    let mut m = mods(mod_field.next()?.parse().ok()?);
    // Enhanced keyboard repeat must survive the decoder: Alt+M is an
    // explicit press gesture, not a toggle on a held key's repeat events.
    let kind = match mod_field.next() {
        Some("3") => return None, // explicit kitty key release
        Some("2") => KeyEventKind::Repeat,
        _ => KeyEventKind::Press,
    };
    let c = match last {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => {
            m |= KeyModifiers::SHIFT;
            KeyCode::BackTab
        }
        b'~' => match first {
            "1" | "7" => KeyCode::Home,
            "2" => KeyCode::Insert,
            "3" => KeyCode::Delete,
            "4" | "8" => KeyCode::End,
            "5" => KeyCode::PageUp,
            "6" => KeyCode::PageDown,
            _ => return None,
        },
        b'u' => {
            let mut codes = first.split(':');
            let primary = codes.next()?.parse().ok()?;
            let shifted = codes
                .next()
                .and_then(|v| v.parse().ok())
                .filter(|_| m.contains(KeyModifiers::SHIFT));
            let code = named(shifted.unwrap_or(primary))?;
            match code {
                KeyCode::Tab if m.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
                other => other,
            }
        }
        _ => return None,
    };
    Some(Input::Key(Event::Key(KeyEvent::new_with_kind(c, m, kind))))
}
impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        if self.buf.len().saturating_add(bytes.len()) > MAX {
            bail!("Tern input exceeds the safe frame limit")
        }
        self.buf.extend_from_slice(bytes);
        self.since = Some(Instant::now());
        let mut pos = 0;
        while pos < self.buf.len() {
            let b = &self.buf[pos..];
            let mut inp = None;
            let used = if b.starts_with(PASTE) {
                let Some(end) = b[PASTE.len()..].windows(END.len()).position(|w| w == END) else {
                    break;
                };
                inp = Some(Input::Key(Event::Paste(
                    String::from_utf8_lossy(&b[PASTE.len()..PASTE.len() + end]).into_owned(),
                )));
                PASTE.len() + end + END.len()
            } else if b[0] != 27 {
                let (n, c) = match b[0] {
                    13 | 10 => (1, KeyCode::Enter),
                    9 => (1, KeyCode::Tab),
                    127 => (1, KeyCode::Backspace),
                    0..=31 => {
                        let v = if b[0] == 0 {
                            ' '
                        } else {
                            char::from(b[0] + 96)
                        };
                        inp = Some(key(KeyCode::Char(v), KeyModifiers::CONTROL));
                        (1, KeyCode::Null)
                    }
                    _ => {
                        let Some((n, c)) = ch(b) else { break };
                        (n, KeyCode::Char(c))
                    }
                };
                if inp.is_none() {
                    inp = Some(key(c, KeyModifiers::NONE))
                }
                n
            } else if b.len() < 2 {
                break;
            } else if matches!(b[1], b'_' | b']' | b'P' | b'^') {
                // Consume complete control strings, never re-interpret unknown
                // OSC/APC/DCS bytes as user keystrokes or approvals.
                let st = b[2..]
                    .windows(2)
                    .position(|w| w == b"\x1b\\")
                    .map(|i| (i + 2, 2));
                let bel = (b[1] == b']')
                    .then(|| b[2..].iter().position(|s| *s == 7))
                    .flatten()
                    .map(|i| (i + 2, 1));
                let Some((end, sz)) = st.into_iter().chain(bel).min_by_key(|v| v.0) else {
                    break;
                };
                for (prefix, hello) in [(b"\x1b_tsp;e;".as_slice(), false), (b"\x1b_tsp;r;", true)]
                {
                    if let Some(body) = b[..end].strip_prefix(prefix)
                        && let Ok(v) = serde_json::from_slice::<Value>(body)
                        && v.is_object()
                    {
                        inp = Some(if hello {
                            Input::Hello(v)
                        } else {
                            Input::Host(v)
                        });
                        break;
                    }
                }
                end + sz
            } else if b[1] == b'[' {
                let Some(last) = b[2..]
                    .iter()
                    .position(|c| (0x40..=0x7e).contains(c))
                    .map(|n| n + 2)
                else {
                    break;
                };
                inp = csi(&b[2..last], b[last]);
                last + 1
            } else if b[1] == b'O' {
                if b.len() < 3 {
                    break;
                }
                inp = csi(&[], b[2]);
                3
            } else if b[1] == 27 {
                inp = Some(key(KeyCode::Esc, KeyModifiers::NONE));
                1
            } else {
                let Some((n, c)) = ch(&b[1..]) else { break };
                inp = Some(key(KeyCode::Char(c), KeyModifiers::ALT));
                n + 1
            };
            if let Some(v) = inp {
                self.ready.push_back(v)
            }
            pos += used;
        }
        self.buf.drain(..pos);
        Ok(())
    }
    pub fn has_partial(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Only during handoff, discard an unfinished packet after 200 ms with
    /// no bytes, or one second total even if bytes keep trickling in. Never
    /// replay its buffered payload as keys; already decoded events survive.
    pub fn expire_handoff_fragment(&mut self, started: Instant, now: Instant) {
        if now.saturating_duration_since(started) >= Duration::from_secs(1)
            || self.since.is_some_and(|last| {
                now.saturating_duration_since(last) >= Duration::from_millis(200)
            })
        {
            self.buf.clear();
        }
    }

    pub fn idle(&mut self) {
        if self.buf == [27]
            && self
                .since
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(40))
        {
            self.buf.clear();
            self.ready.push_back(key(KeyCode::Esc, KeyModifiers::NONE));
        }
    }
}
