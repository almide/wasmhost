// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A run's questions as the program reads them, and its answers as it writes
// them: cells, each an i64 LE length and that many bytes, a number an
// eight-byte i64 LE cell. src/mod.almd reads and writes the same layout.
// Adapted from crates/almide-rt-core/src/wasmhost_frame_core.rs of
// almide/almide at 678184cf97. `include!`d into wasmhost_engine.rs, whose
// imports and types it shares.

/// The frame's cells, read in order.
struct Cells<'a> {
    rest: &'a [u8],
}

impl<'a> Cells<'a> {
    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let malformed = || "a malformed answer".to_string();
        let (head, tail) = self.rest.split_at_checked(8).ok_or_else(malformed)?;
        let n = usize::try_from(i64::from_le_bytes(head.try_into().map_err(|_| malformed())?)).map_err(|_| malformed())?;
        let (cell, rest) = tail.split_at_checked(n).ok_or_else(malformed)?;
        self.rest = rest;
        Ok(cell)
    }

    fn int(&mut self) -> Result<i64, String> {
        let cell = self.bytes()?;
        Ok(i64::from_le_bytes(cell.try_into().map_err(|_| "a malformed answer".to_string())?))
    }

    fn text(&mut self) -> Result<String, String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| "a malformed answer".to_string())
    }

    fn count(&mut self) -> Result<usize, String> {
        usize::try_from(self.int()?).map_err(|_| "a malformed answer".to_string())
    }
}

fn cell(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as i64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn int(out: &mut Vec<u8>, n: i64) {
    cell(out, &n.to_le_bytes());
}

fn texts(out: &mut Vec<u8>, items: &[String]) {
    int(out, items.len() as i64);
    for item in items {
        cell(out, item.as_bytes());
    }
}

/// An outgoing request as the program reads it: method, scheme, host, port,
/// path, query, header names, header values, the body's state (0 not read,
/// 1 read, 2 too large) and the body.
fn asked(out: &mut Vec<u8>, head: &Head, seen: &Seen) {
    for text in [&head.method, &head.scheme, &head.host] {
        cell(out, text.as_bytes());
    }
    int(out, i64::from(head.port));
    cell(out, head.path.as_bytes());
    cell(out, head.query.as_bytes());
    texts(out, &head.headers.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>());
    texts(out, &head.headers.iter().map(|(_, value)| value.clone()).collect::<Vec<_>>());
    let (state, body): (i64, &[u8]) = match seen {
        Seen::NotRead => (0, &[]),
        Seen::Read(bytes) => (1, bytes),
        Seen::TooLarge => (2, &[]),
    };
    int(out, state);
    cell(out, body);
}

/// A question as the program reads it: its kind (0 socket, 1 lookup, 2
/// request, 3 sent), then what the policy's function is given.
fn question(call: &Call) -> (i64, Vec<u8>) {
    let mut out = Vec::new();
    let kind = match call {
        Call::Socket(used, address) => {
            int(&mut out, 0);
            cell(&mut out, used.as_bytes());
            cell(&mut out, address.ip().to_string().as_bytes());
            int(&mut out, i64::from(address.port()));
            0
        }
        Call::Lookup(name) => {
            int(&mut out, 1);
            cell(&mut out, name.as_bytes());
            1
        }
        Call::Request(head, seen) => {
            int(&mut out, 2);
            asked(&mut out, head, seen);
            2
        }
        Call::Sent(head, seen, sent) => {
            int(&mut out, 3);
            asked(&mut out, head, seen);
            match sent {
                Sent::Received { address, status, headers, body } => {
                    int(&mut out, 1);
                    cell(&mut out, address.to_string().as_bytes());
                    int(&mut out, i64::from(*status));
                    texts(&mut out, &headers.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>());
                    texts(&mut out, &headers.iter().map(|(_, value)| value.clone()).collect::<Vec<_>>());
                    int(&mut out, i64::from(body.is_some()));
                    cell(&mut out, body.as_deref().unwrap_or_default());
                }
                Sent::NotSent(error) => {
                    int(&mut out, 0);
                    cell(&mut out, error.as_bytes());
                    int(&mut out, 0);
                    texts(&mut out, &[]);
                    texts(&mut out, &[]);
                    int(&mut out, 0);
                    cell(&mut out, &[]);
                }
            }
            3
        }
    };
    (kind, out)
}

/// The program's answer to a question of `kind`, read from its cells:
/// a socket use is (0 deny, 1 allow, 2 bind at) and an address and a port;
/// a lookup is (0 refused, 1 found) and the addresses; a request is the
/// reply's cells as [`PolicyReply`] lists them; what became of a request
/// sent on is noted, whatever the cells hold.
fn answer_of(kind: i64, c: &mut Cells<'_>) -> Result<Answer, String> {
    let list = |c: &mut Cells<'_>| -> Result<Vec<String>, String> { (0..c.count()?).map(|_| c.text()).collect() };
    Ok(match kind {
        0 => Answer::Socket(socket_reply_of(c.int()?, &c.text()?, c.int()?)),
        1 => {
            let found = c.int()? != 0;
            Answer::Addresses(if found { Some(addresses_of(&list(c)?)) } else { None })
        }
        2 => {
            let k = c.int()?;
            let number = c.int()?;
            let message = c.text()?;
            let addresses = list(c)?;
            let names = list(c)?;
            let values = list(c)?;
            let keep = c.int()? != 0;
            let body = c.bytes()?.to_vec();
            let replace = c.bytes()?;
            Answer::Reply(reply_of(PolicyReply {
                kind: k,
                number,
                message,
                addresses: &addresses,
                headers: names.into_iter().zip(values).collect(),
                keep,
                body,
                replace,
            }))
        }
        _ => Answer::Noted,
    })
}
