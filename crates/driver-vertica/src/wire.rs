//! Vertica's client protocol, version 3.0: PostgreSQL's (startup, simple
//! queries, cancel requests) with Vertica's own password hashes and type
//! numbers.

use std::{
    io::{self, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use md5::Md5;
use sha2::{Digest as _, Sha512};

const PROTOCOL: i32 = 3 << 16;
const SSL_REQUEST: i32 = 80877103;
const CANCEL_REQUEST: i32 = 80877102;

/// How the connection asks for TLS, as `sslmode` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tls {
    Disable,
    /// TLS where the server offers it.
    Prefer,
    Require,
}

impl Tls {
    pub fn from_mode(mode: &str) -> Self {
        match mode {
            "disable" => Tls::Disable,
            "require" => Tls::Require,
            _ => Tls::Prefer,
        }
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// A column of a result: its name and Vertica's number for its type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_oid: u32,
}

/// One statement's result: its columns and rows (text, NULL as None), or
/// none for a statement without them.
#[derive(Debug, Default)]
pub struct Reply {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
    /// CommandComplete's tag: `SELECT`, `CREATE TABLE`…
    pub tag: String,
}

/// Where a session's cancel requests go, and the key that says which.
#[derive(Clone, Debug)]
pub struct CancelKey {
    host: String,
    port: u16,
    pid: i32,
    key: i32,
}

impl CancelKey {
    /// Ask the server to stop what the session runs: a request of its own
    /// connection, as PostgreSQL's.
    pub fn cancel(&self) -> Result<()> {
        let mut stream = connect_tcp(&self.host, self.port)?;
        let mut message = Vec::with_capacity(16);
        for n in [16, CANCEL_REQUEST, self.pid, self.key] {
            message.extend(n.to_be_bytes());
        }
        stream.write_all(&message)?;
        Ok(())
    }
}

pub struct Connection {
    stream: BufReader<Stream>,
    cancel: CancelKey,
}

fn connect_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let address = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("looking up {host}"))?
        .next()
        .with_context(|| format!("{host} has no address"))?;
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))
        .with_context(|| format!("connecting to {host}:{port}"))?;
    stream.set_nodelay(true).ok();
    Ok(stream)
}

/// A message: its type byte, then its length (itself included) and body.
fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(kind);
    out.extend(((body.len() + 4) as i32).to_be_bytes());
    out.extend(body);
    out
}

fn cstring(out: &mut Vec<u8>, text: &str) {
    out.extend(text.as_bytes());
    out.push(0);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The password message's text for an authentication request: `md5`
/// hashes with the user then the salt (PostgreSQL's), `sha512` with the
/// user's salt then the salt (Vertica's).
pub fn hashed_password(password: &str, user: &str, code: i32, salt: &[u8], user_salt: &[u8]) -> Result<Vec<u8>> {
    Ok(match code {
        3 => password.as_bytes().to_vec(),
        5 | 65541 => {
            let first = hex(&Md5::new().chain_update(password).chain_update(user).finalize());
            let second = hex(&Md5::new().chain_update(first).chain_update(salt).finalize());
            format!("md5{second}").into_bytes()
        }
        65536 | 66048 => {
            let first = hex(&Sha512::new().chain_update(password).chain_update(user_salt).finalize());
            let second = hex(&Sha512::new().chain_update(first).chain_update(salt).finalize());
            format!("sha512{second}").into_bytes()
        }
        2 | 7 | 8 | 9 => bail!("Vertica asks for Kerberos (GSS), which TableMinus doesn't speak"),
        12 => bail!("Vertica asks for OAuth, which TableMinus doesn't speak"),
        other => bail!("Vertica asks for an authentication TableMinus doesn't know ({other})"),
    })
}

/// An ErrorResponse's or NoticeResponse's fields as one line: the message,
/// then its detail and hint.
fn error_text(body: &[u8]) -> String {
    let mut message = String::new();
    let mut more = Vec::new();
    for field in body.split(|b| *b == 0).filter(|f| !f.is_empty()) {
        let text = String::from_utf8_lossy(&field[1..]).into_owned();
        match field[0] {
            b'M' => message = text,
            b'D' => more.push(text),
            b'H' => more.push(format!("Hint: {text}")),
            _ => {}
        }
    }
    std::iter::once(message).chain(more).collect::<Vec<_>>().join("\n")
}

impl Connection {
    pub fn connect(host: &str, port: u16, user: &str, password: &str, database: &str, tls: Tls) -> Result<Self> {
        let mut tcp = connect_tcp(host, port)?;
        let stream = match tls {
            Tls::Disable => Stream::Plain(tcp),
            Tls::Prefer | Tls::Require => {
                let mut request = Vec::with_capacity(8);
                request.extend(8i32.to_be_bytes());
                request.extend(SSL_REQUEST.to_be_bytes());
                tcp.write_all(&request)?;
                let mut answer = [0u8];
                tcp.read_exact(&mut answer).context("asking Vertica for TLS")?;
                match (answer[0], tls) {
                    (b'S', _) => {
                        // As PostgreSQL's `require`: encrypted, the
                        // certificate taken as it is.
                        let connector = native_tls::TlsConnector::builder()
                            .danger_accept_invalid_certs(true)
                            .danger_accept_invalid_hostnames(true)
                            .build()?;
                        Stream::Tls(Box::new(connector.connect(host, tcp).map_err(|e| anyhow!("TLS with Vertica: {e}"))?))
                    }
                    (_, Tls::Require) => bail!("Vertica doesn't offer TLS, which SSL mode requires"),
                    _ => Stream::Plain(tcp),
                }
            }
        };
        let mut connection = Self {
            stream: BufReader::new(stream),
            cancel: CancelKey { host: host.into(), port, pid: 0, key: 0 },
        };
        connection.start(user, password, database)?;
        Ok(connection)
    }

    pub fn cancel_key(&self) -> CancelKey {
        self.cancel.clone()
    }

    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let stream = self.stream.get_mut();
        stream.write_all(bytes)?;
        stream.flush()?;
        Ok(())
    }

    fn receive(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        self.stream.read_exact(&mut head).context("Vertica closed the connection")?;
        let length = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
        if !(4..=1 << 30).contains(&length) {
            bail!("Vertica sent a message TableMinus can't read");
        }
        let mut body = vec![0u8; length as usize - 4];
        self.stream.read_exact(&mut body)?;
        Ok((head[0], body))
    }

    fn start(&mut self, user: &str, password: &str, database: &str) -> Result<()> {
        let mut body = PROTOCOL.to_be_bytes().to_vec();
        for (key, value) in [("user", user), ("database", database)] {
            if !value.is_empty() {
                cstring(&mut body, key);
                cstring(&mut body, value);
            }
        }
        body.push(0);
        let mut startup = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        startup.extend(body);
        self.send(&startup)?;
        loop {
            let (kind, body) = self.receive()?;
            match kind {
                b'R' => {
                    let code = i32::from_be_bytes(body.get(..4).context("a short message")?.try_into()?);
                    if code == 0 {
                        continue;
                    }
                    let salt = body.get(4..8).unwrap_or_default();
                    let user_salt = match body.get(8..12) {
                        Some(n) => {
                            let n = u32::from_be_bytes(n.try_into()?) as usize;
                            body.get(12..12 + n).unwrap_or_default()
                        }
                        None => &[],
                    };
                    let mut answer = hashed_password(password, user, code, salt, user_salt)?;
                    answer.push(0);
                    self.send(&message(b'p', &answer))?;
                }
                b'K' if body.len() >= 8 => {
                    self.cancel.pid = i32::from_be_bytes(body[..4].try_into()?);
                    self.cancel.key = i32::from_be_bytes(body[4..8].try_into()?);
                }
                b'E' => bail!("{}", error_text(&body)),
                b'Z' => return Ok(()),
                // ParameterStatus, notices.
                _ => {}
            }
        }
    }

    /// Run one statement (or several: each one's reply).
    pub fn query(&mut self, sql: &str) -> Result<Vec<Reply>> {
        let mut body = Vec::with_capacity(sql.len() + 1);
        cstring(&mut body, sql);
        self.send(&message(b'Q', &body))?;
        let mut replies = Vec::new();
        let mut current = Reply::default();
        let mut failed: Option<String> = None;
        loop {
            let (kind, body) = self.receive()?;
            match kind {
                b'T' => current.columns = row_description(&body)?,
                b'D' => current.rows.push(data_row(&body)?),
                b'C' => {
                    current.tag = String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(&body)).into_owned();
                    replies.push(std::mem::take(&mut current));
                }
                b'I' => current = Reply::default(),
                b'E' => failed = Some(error_text(&body)),
                // COPY … FROM STDIN: there's no file to send.
                b'G' => {
                    let mut reason = Vec::new();
                    cstring(&mut reason, "TableMinus doesn't send files to COPY: use COPY … FROM a path on the server");
                    self.send(&message(b'f', &reason))?;
                }
                b'Z' => {
                    return match failed {
                        Some(error) => Err(anyhow!(error)),
                        None => Ok(replies),
                    };
                }
                // ParameterStatus, notices.
                _ => {}
            }
        }
    }
}

fn read_u16(body: &[u8], at: &mut usize) -> Result<u16> {
    let bytes = body.get(*at..*at + 2).context("a short message")?;
    *at += 2;
    Ok(u16::from_be_bytes(bytes.try_into()?))
}

fn read_i32(body: &[u8], at: &mut usize) -> Result<i32> {
    let bytes = body.get(*at..*at + 4).context("a short message")?;
    *at += 4;
    Ok(i32::from_be_bytes(bytes.try_into()?))
}

fn row_description(body: &[u8]) -> Result<Vec<Column>> {
    let mut at = 0;
    let count = read_u16(body, &mut at)?;
    let mut columns = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let end = body[at..].iter().position(|b| *b == 0).context("a short message")? + at;
        let name = String::from_utf8_lossy(&body[at..end]).into_owned();
        at = end + 1;
        read_i32(body, &mut at)?; // table
        read_u16(body, &mut at)?; // column number
        let type_oid = read_i32(body, &mut at)? as u32;
        read_u16(body, &mut at)?; // size
        read_i32(body, &mut at)?; // modifier
        read_u16(body, &mut at)?; // format
        columns.push(Column { name, type_oid });
    }
    Ok(columns)
}

fn data_row(body: &[u8]) -> Result<Vec<Option<Vec<u8>>>> {
    let mut at = 0;
    let count = read_u16(body, &mut at)?;
    let mut cells = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let length = read_i32(body, &mut at)?;
        if length < 0 {
            cells.push(None);
            continue;
        }
        let bytes = body.get(at..at + length as usize).context("a short message")?;
        at += length as usize;
        cells.push(Some(bytes.to_vec()));
    }
    Ok(cells)
}

/// A fake server for tests: it answers the startup as `auth` says, then
/// each query with what `answer` gives.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::net::TcpListener;

    pub enum Answer {
        Rows(Vec<(&'static str, u32)>, Vec<Vec<Option<&'static str>>>, &'static str),
        Done(&'static str),
        Error(&'static str),
    }

    fn row_description(columns: &[(&str, u32)]) -> Vec<u8> {
        let mut body = (columns.len() as u16).to_be_bytes().to_vec();
        for (name, oid) in columns {
            cstring(&mut body, name);
            body.extend(0i32.to_be_bytes());
            body.extend(0u16.to_be_bytes());
            body.extend(oid.to_be_bytes());
            body.extend(8u16.to_be_bytes());
            body.extend((-1i32).to_be_bytes());
            body.extend(0u16.to_be_bytes());
        }
        message(b'T', &body)
    }

    fn data_row(cells: &[Option<&str>]) -> Vec<u8> {
        let mut body = (cells.len() as u16).to_be_bytes().to_vec();
        for cell in cells {
            match cell {
                Some(text) => {
                    body.extend((text.len() as i32).to_be_bytes());
                    body.extend(text.as_bytes());
                }
                None => body.extend((-1i32).to_be_bytes()),
            }
        }
        message(b'D', &body)
    }

    /// Serve one connection on a free port; its queries go to `answer`
    /// (and come back through `seen`).
    pub fn serve(
        auth: Vec<u8>,
        expected_password: Option<Vec<u8>>,
        answer: impl Fn(&str) -> Vec<Answer> + Send + 'static,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut length = [0u8; 4];
            stream.read_exact(&mut length).unwrap();
            let mut startup = vec![0u8; i32::from_be_bytes(length) as usize - 4];
            stream.read_exact(&mut startup).unwrap();
            // An SSL request: no TLS here; then the startup itself.
            if startup == SSL_REQUEST.to_be_bytes() {
                stream.write_all(b"N").unwrap();
                stream.read_exact(&mut length).unwrap();
                startup = vec![0u8; i32::from_be_bytes(length) as usize - 4];
                stream.read_exact(&mut startup).unwrap();
            }
            tx.send(String::from_utf8_lossy(&startup[4..]).replace('\0', " ").trim().to_string()).unwrap();
            stream.write_all(&message(b'R', &auth)).unwrap();
            if let Some(expected) = expected_password {
                let mut head = [0u8; 5];
                stream.read_exact(&mut head).unwrap();
                let mut body = vec![0u8; i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
                stream.read_exact(&mut body).unwrap();
                if body.strip_suffix(&[0]).unwrap() != expected {
                    let mut error = vec![b'M'];
                    error.extend(b"Invalid username or password\0\0");
                    stream.write_all(&message(b'E', &error)).unwrap();
                    return;
                }
                stream.write_all(&message(b'R', &0i32.to_be_bytes())).unwrap();
            }
            let mut out = message(b'S', b"server_version\0v24.4.0-0\0");
            out.extend(message(b'K', &[0, 0, 0, 7, 0, 0, 0, 9]));
            out.extend(message(b'Z', b"I"));
            stream.write_all(&out).unwrap();
            loop {
                let mut head = [0u8; 5];
                if stream.read_exact(&mut head).is_err() {
                    return;
                }
                let mut body = vec![0u8; i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
                stream.read_exact(&mut body).unwrap();
                let sql = String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(&body)).into_owned();
                tx.send(sql.clone()).ok();
                let mut out = Vec::new();
                for answer in answer(&sql) {
                    match answer {
                        Answer::Rows(columns, rows, tag) => {
                            out.extend(row_description(&columns));
                            for row in rows {
                                out.extend(data_row(&row));
                            }
                            let mut body = Vec::new();
                            cstring(&mut body, tag);
                            out.extend(message(b'C', &body));
                        }
                        Answer::Done(tag) => {
                            let mut body = Vec::new();
                            cstring(&mut body, tag);
                            out.extend(message(b'C', &body));
                        }
                        Answer::Error(text) => {
                            let mut body = vec![b'S'];
                            body.extend(b"ERROR\0");
                            body.push(b'M');
                            cstring(&mut body, text);
                            body.push(0);
                            out.extend(message(b'E', &body));
                        }
                    }
                }
                out.extend(message(b'Z', b"I"));
                stream.write_all(&out).unwrap();
            }
        });
        (port, seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_hash_as_vertica_asks() {
        // PostgreSQL's md5: md5(md5(password + user).hex + salt).
        assert_eq!(
            hashed_password("secret", "dbadmin", 5, b"salt", &[]).unwrap(),
            b"md54b36035ce749555c0edab7f6fe72dee1".to_vec()
        );
        assert_eq!(hashed_password("secret", "dbadmin", 3, &[], &[]).unwrap(), b"secret".to_vec());
        // Worked out in Python: sha512(sha512(password + user salt).hex + salt).
        assert_eq!(
            String::from_utf8(hashed_password("secret", "dbadmin", 66048, b"salt", b"usersalt").unwrap()).unwrap(),
            "sha51232ac7607d03baf20ed1b4e760de4cdfb958d0f147d19623fc5fc2cb806bd9418fef08e7d9e84f45129eb210c4738c06af59adb72dbaeb55fb05c88306e9e02ec"
        );
        assert!(hashed_password("secret", "dbadmin", 7, &[], &[]).unwrap_err().to_string().contains("Kerberos"));
    }

    #[test]
    fn connects_with_a_password_and_reads_replies() {
        let mut auth = 5i32.to_be_bytes().to_vec();
        auth.extend(b"salt");
        let expected = hashed_password("secret", "dbadmin", 5, b"salt", &[]).unwrap();
        let (port, seen) = fake::serve(auth, Some(expected), |sql| match sql {
            "SELECT 1" => vec![fake::Answer::Rows(vec![("one", 6), ("name", 9)], vec![vec![Some("1"), None]], "SELECT")],
            _ => vec![fake::Answer::Error("Syntax error at or near \"nope\"")],
        });
        let mut connection = Connection::connect("127.0.0.1", port, "dbadmin", "secret", "VMart", Tls::Prefer).unwrap();
        assert_eq!(seen.recv().unwrap(), "user dbadmin database VMart");
        let replies = connection.query("SELECT 1").unwrap();
        assert_eq!(replies[0].columns, [Column { name: "one".into(), type_oid: 6 }, Column { name: "name".into(), type_oid: 9 }]);
        assert_eq!(replies[0].rows, vec![vec![Some(b"1".to_vec()), None]]);
        let error = connection.query("nope").unwrap_err().to_string();
        assert_eq!(error, "Syntax error at or near \"nope\"");
        // The session goes on after an error.
        assert_eq!(connection.query("SELECT 1").unwrap().len(), 1);
        assert_eq!((connection.cancel.pid, connection.cancel.key), (7, 9));
    }

    #[test]
    fn a_wrong_password_says_so() {
        let mut auth = 66048i32.to_be_bytes().to_vec();
        auth.extend(b"salt");
        auth.extend(8u32.to_be_bytes());
        auth.extend(b"usersalt");
        let expected = hashed_password("right", "dbadmin", 66048, b"salt", b"usersalt").unwrap();
        let (port, _seen) = fake::serve(auth, Some(expected), |_| vec![]);
        let error = Connection::connect("127.0.0.1", port, "dbadmin", "wrong", "", Tls::Disable).err().unwrap();
        assert_eq!(error.to_string(), "Invalid username or password");
    }
}
