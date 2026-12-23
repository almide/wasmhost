// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A wasi:http handler served on an address of this machine by wasmhost's own
// server: hyper's HTTP/1.1 over tokio, on wasmtime-wasi's runtime, and
// wasmtime-wasi-http's ProxyHandler, whose one instance of a WASI 0.3
// handler takes requests side by side (a 0.2 handler, or one the program
// does not let serve more than one request, is given an instance a request).
// The program takes, on its own thread, with `served_next`, what is its to
// decide: each question an instance's network asks, each request that ended
// without a response, and, when it asks for them, each request's head before
// the handler sees it. It answers each with `served_answer`, `served_respond`
// or `served_pass`. A response the handler gives is sent as it is, with the
// headers the program said to set on it. Nothing here calls into Almide.
// `include!`d into wasmhost_engine.rs, whose imports and types it shares.

use wasmtime_wasi_http::handler::{HandlerState, Instance as ServedInstance, ProxyHandler, ShouldAccept, WorkerExpiration, WorkerState, WorkerStatus};

/// What the server puts to the program's thread, beside its instances'
/// questions.
enum ServedEvent {
    /// A request's head, its body not yet read, and where the program's
    /// decision goes.
    Arrived { head: ServedHead, reply: tokio::sync::oneshot::Sender<Decision> },
    /// A request the handler gave no response to: how its run ended, as a
    /// run's end frame, and where the response the program gives goes.
    Unanswered { ended: Vec<u8>, reply: tokio::sync::oneshot::Sender<Decision> },
    /// The server stopped taking connections.
    Stopped,
}

/// A request's head as the server read it.
struct ServedHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    peer: String,
}

/// What the program decides about a request: hand it to the handler, or
/// send this response.
enum Decision {
    Pass,
    Respond(http::Response<WasiBody>),
}

/// What waits for the program's answer, by the number `served_next` gave it.
enum Waiting {
    Question(i64, tokio::sync::oneshot::Sender<Answer>),
    Request(tokio::sync::oneshot::Sender<Decision>),
}

/// A server `serve_handler` started.
struct Server {
    rx: Mutex<tokio::sync::mpsc::UnboundedReceiver<Message>>,
    waiting: Mutex<HashMap<i64, Waiting>>,
    next: AtomicI64,
    stop: Arc<tokio::sync::Notify>,
    _accept: wasmtime_wasi::runtime::AbortOnDropJoinHandle<()>,
}

/// The servers of this process, by the handle `serve_handler` gave.
static SERVERS: LazyLock<RwLock<HashMap<i64, Arc<Server>>>> = LazyLock::new(Default::default);

fn server(handle: i64) -> Option<Arc<Server>> {
    SERVERS.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&handle).cloned()
}

/// What every instance of a served handler is made from, and what each
/// request is handled with.
struct Serving {
    handler: Arc<Handler>,
    /// The program's two switches (sockets, lookups).
    net: (bool, bool),
    /// Where every instance's questions go: the server's channel.
    asker: Asker,
    to_program: tokio::sync::mpsc::UnboundedSender<Message>,
    /// Whether each request's head is the program's to decide on first.
    ask_each: bool,
    /// The headers set on every response the handler gives.
    set: Vec<(http::HeaderName, http::HeaderValue)>,
    /// The address served on, the authority of a request that names none.
    bound: SocketAddr,
}

impl HandlerState for Serving {
    type StoreData = ComponentCtx;
    type WorkerExpiration = Expiry;
    type WorkerState = Worker;

    fn instantiate(&self) -> impl Future<Output = wasmtime::Result<ServedInstance<ComponentCtx, Expiry, Worker>>> + Send {
        async move {
            let h = &self.handler;
            let given = given(&h.settings, Input::Closed, None, Some(self.net), Some(self.asker.clone())).map_err(Error::msg)?;
            let mut store = Store::new(&h.engine, component_ctx(given, &h.settings, &Usage::new()));
            store.limiter(|ctx| &mut ctx.limits);
            if h.settings.fuel > 0 {
                store.set_fuel(h.settings.fuel)?;
            }
            let deadline = (h.settings.timeout_ms > 0).then(|| Duration::from_millis(h.settings.timeout_ms));
            if deadline.is_some() {
                store.epoch_deadline_async_yield_and_update(1);
            }
            let proxy = h.pre.instantiate_async(&mut store).await?;
            Ok(ServedInstance { store, proxy, view: http_view, expiration: Expiry { deadline, timer: None }, state: Worker { shared: h.reuse, deadline } })
        }
    }
}

/// An instance's own state: whether it takes more than one request, and
/// each request's deadline.
struct Worker {
    shared: bool,
    deadline: Option<Duration>,
}

impl WorkerState for Worker {
    type StoreData = ComponentCtx;
    type RequestData = ();

    fn should_accept_request(&self, _concurrent: usize, total: usize) -> ShouldAccept {
        if self.shared || total == 0 { ShouldAccept::Yes } else { ShouldAccept::Never }
    }

    /// The returned future ending is the request's deadline passing.
    fn on_request_start(&self, _store: wasmtime::StoreContextMut<'_, ComponentCtx>, _data: (), _group: wasmtime::component::TaskGroupId) -> Pin<Box<dyn Future<Output = ()> + 'static + Send + Sync>> {
        match self.deadline {
            Some(limit) => Box::pin(tokio::time::sleep(limit)),
            None => Box::pin(std::future::pending()),
        }
    }

    /// An instance that ended: its requests were each told how.
    fn drop(&self, _store: Store<ComponentCtx>, _result: Result<(), Error>) {}
}

/// How long past a request's deadline an instance may live before it is
/// dropped from outside its own event loop.
const GRACE: Duration = Duration::from_millis(250);

/// Drops an instance whose requests are all past their deadline, from
/// outside the instance's event loop. Without a deadline an instance is
/// kept.
struct Expiry {
    deadline: Option<Duration>,
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl WorkerExpiration for Expiry {
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>, status: WorkerStatus, start: Instant) -> Poll<()> {
        let this = self.get_mut();
        match (status, this.deadline) {
            (WorkerStatus::Requests, Some(limit)) => {
                let timer = this.timer.insert(Box::pin(tokio::time::sleep_until((start + limit + GRACE).into())));
                timer.as_mut().poll(cx)
            }
            _ => Poll::Pending,
        }
    }
}

/// A request the program never answered: its connection is closed.
#[derive(Debug)]
struct Unanswered;

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unanswered")
    }
}

impl std::error::Error for Unanswered {}

/// One request: its head to the program first when it asks for each, then
/// the handler; a request the handler gives no response to is the
/// program's to answer. A request line carries only a path, and wasi:http
/// wants a whole URL, so the scheme and the authority are filled in from the
/// `Host` header or, without one, from the address served on.
async fn respond(serving: ProxyHandler<Serving>, request: hyper::Request<hyper::body::Incoming>, peer: SocketAddr) -> Result<hyper::Response<WasiBody>, Unanswered> {
    let s = serving.state();
    let (mut parts, body) = request.into_parts();
    if parts.uri.scheme().is_none() {
        let authority = parts.headers.get(http::header::HOST).and_then(|host| host.to_str().ok()).map(str::to_owned).unwrap_or_else(|| s.bound.to_string());
        let target = parts.uri.path_and_query().map(|target| target.as_str()).unwrap_or("/").to_owned();
        if let Ok(uri) = http::Uri::builder().scheme("http").authority(authority).path_and_query(target).build() {
            parts.uri = uri;
        }
    }
    if s.ask_each {
        let head = ServedHead {
            method: parts.method.as_str().to_string(),
            target: parts.uri.path_and_query().map(|target| target.as_str()).unwrap_or("/").to_string(),
            headers: header_pairs(&parts.headers),
            peer: peer.to_string(),
        };
        let (reply, decided) = tokio::sync::oneshot::channel();
        s.to_program.send(Message::Served(ServedEvent::Arrived { head, reply })).map_err(|_| Unanswered)?;
        match decided.await {
            Ok(Decision::Pass) => {}
            Ok(Decision::Respond(response)) => return Ok(response),
            Err(_) => return Err(Unanswered),
        }
    }
    let body = body.map_err(HttpError::from).boxed_unsync();
    match serving.handle((), http::Request::from_parts(parts, body)).await {
        Ok(mut response) => {
            for (name, value) in &s.set {
                response.headers_mut().insert(name.clone(), value.clone());
            }
            Ok(response)
        }
        Err(error) => {
            let ended = end_frame(no_response(error), None, Used::default());
            let (reply, decided) = tokio::sync::oneshot::channel();
            s.to_program.send(Message::Served(ServedEvent::Unanswered { ended, reply })).map_err(|_| Unanswered)?;
            match decided.await {
                Ok(Decision::Respond(response)) => Ok(response),
                _ => Err(Unanswered),
            }
        }
    }
}

/// A connection as hyper reads and writes it: tokio's socket, read through a
/// buffer of the connection's own, as large as hyper's own read buffer, so
/// that nothing here is `unsafe`. Its writes go out as hyper makes them, not
/// held back for a segment's worth (TCP_NODELAY).
struct Connection {
    stream: tokio::net::TcpStream,
    scratch: Vec<u8>,
}

/// The most one read of a connection takes.
const READ_AT_MOST: usize = 1 << 20;

impl Connection {
    fn of(stream: tokio::net::TcpStream) -> Connection {
        let _ = stream.set_nodelay(true);
        Connection { stream, scratch: Vec::new() }
    }
}

impl hyper::rt::Read for Connection {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, mut buf: hyper::rt::ReadBufCursor<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let room = buf.remaining().min(READ_AT_MOST);
        if this.scratch.len() < room {
            this.scratch.resize(room, 0);
        }
        let mut read = tokio::io::ReadBuf::new(&mut this.scratch[..room]);
        ready!(tokio::io::AsyncRead::poll_read(Pin::new(&mut this.stream), cx, &mut read))?;
        buf.put_slice(read.filled());
        Poll::Ready(Ok(()))
    }
}

impl hyper::rt::Write for Connection {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(Pin::new(&mut self.get_mut().stream), cx, buf)
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[std::io::IoSlice<'_>]) -> Poll<std::io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write_vectored(Pin::new(&mut self.get_mut().stream), cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().stream), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().stream), cx)
    }
}

/// Takes connections until the program stops the server or, when it asked
/// for that, until SIGINT or SIGTERM; then tells the program it stopped.
async fn accept(listener: tokio::net::TcpListener, serving: ProxyHandler<Serving>, stop: Arc<tokio::sync::Notify>, to_program: tokio::sync::mpsc::UnboundedSender<Message>, on_signal: bool) {
    let signalled = async move {
        if !on_signal {
            return std::future::pending::<()>().await;
        }
        use tokio::signal::unix::{signal, SignalKind};
        match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
            (Ok(mut terminate), Ok(mut interrupt)) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = interrupt.recv() => {}
                }
            }
            _ => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(signalled);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                let serving = serving.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| respond(serving.clone(), request, peer));
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(Connection::of(stream), service).await;
                });
            }
            _ = &mut signalled => break,
            _ = stop.notified() => break,
        }
    }
    let _ = to_program.send(Message::Served(ServedEvent::Stopped));
}

/// Serves the handler prepared as `handle` on `address`:`port`, which
/// src/mod.almd has listened on for the program first. `ask_each`: each
/// request's head is the program's to decide on before the handler sees it;
/// `set`, the headers set on every response the handler gives, in place of
/// any of the same name; `sockets` and `lookups`, the program's two switches
/// for every instance's network; `on_signal`, SIGINT and SIGTERM stop the
/// server. The frame's number is the server's handle, its text the address
/// served on.
#[allow(clippy::too_many_arguments)]
pub fn serve_handler(handle: i64, address: &str, port: i64, ask_each: bool, set_names: &[String], set_values: &[String], sockets: bool, lookups: bool, on_signal: bool) -> Vec<u8> {
    let Some(found) = handler(handle) else { return not_started("no handler is prepared under this handle, or it was stopped".to_string()) };
    if found.settings.capture > 0 {
        return not_started("a served handler writes to this process's stdout and stderr; its output is not captured".to_string());
    }
    let mut set = Vec::new();
    for (name, value) in set_names.iter().zip(set_values) {
        match (http::HeaderName::from_bytes(name.as_bytes()), http::HeaderValue::from_str(value)) {
            (Ok(name), Ok(value)) => set.push((name, value)),
            _ => return not_started(format!("{name}: {value} is not a header")),
        }
    }
    let (Ok(ip), Ok(port)) = (address.parse::<IpAddr>(), u16::try_from(port)) else { return not_started(format!("{address} and {port} are not an address and a port")) };
    let listener = match wasmtime_wasi::runtime::in_tokio(tokio::net::TcpListener::bind(SocketAddr::new(ip, port))) {
        Ok(listener) => listener,
        Err(error) => return not_started(format!("cannot listen on {}: {error}", SocketAddr::new(ip, port))),
    };
    let bound = listener.local_addr().unwrap_or_else(|_| SocketAddr::new(ip, port));
    let (to_program, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let serving = ProxyHandler::new(Serving { handler: found, net: (sockets, lookups), asker: Asker::new(to_program.clone()), to_program: to_program.clone(), ask_each, set, bound });
    let stop = Arc::new(tokio::sync::Notify::new());
    let accepting = wasmtime_wasi::runtime::spawn(accept(listener, serving, stop.clone(), to_program, on_signal));
    let number = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let s = Arc::new(Server { rx: Mutex::new(rx), waiting: Mutex::default(), next: AtomicI64::new(1), stop, _accept: accepting });
    SERVERS.write().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(number, s);
    frame(READY, number, &bound.to_string(), &[], &[])
}

/// Waits for what the server `handle` has next for the program: a question
/// (kind 9, as `step` brings one, with the number its answer is given under
/// after the five cells), a request's head (kind 11: its number, the method,
/// the target, the address it came from, then the header names and values),
/// a request that ended without a response (kind 12: its number, and how the
/// run ended as a run's end frame), or the server's end (kind 13), after
/// which the handle is gone.
pub fn served_next(handle: i64) -> Vec<u8> {
    let Some(s) = server(handle) else { return frame(SERVER_STOPPED, 0, "", &[], &[]) };
    let message = held(&s.rx).blocking_recv();
    let number = s.next.fetch_add(1, Ordering::Relaxed);
    match message {
        Some(Message::Ask(call, reply)) => {
            let (kind, question) = question(&call);
            held(&s.waiting).insert(number, Waiting::Question(kind, reply));
            let mut f = frame(ASKED, kind, "", &question, &[]);
            int(&mut f, number);
            f
        }
        Some(Message::Served(ServedEvent::Arrived { head, reply })) => {
            held(&s.waiting).insert(number, Waiting::Request(reply));
            let mut f = frame(ARRIVED, number, &head.method, head.target.as_bytes(), head.peer.as_bytes());
            texts(&mut f, &head.headers.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>());
            texts(&mut f, &head.headers.iter().map(|(_, value)| value.clone()).collect::<Vec<_>>());
            f
        }
        Some(Message::Served(ServedEvent::Unanswered { ended, reply })) => {
            held(&s.waiting).insert(number, Waiting::Request(reply));
            frame(UNANSWERED, number, "", &ended, &[])
        }
        Some(Message::Served(ServedEvent::Stopped)) | None => {
            SERVERS.write().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&handle);
            frame(SERVER_STOPPED, 0, "", &[], &[])
        }
    }
}

/// Gives the question `number` of the server `handle` its answer (one that
/// does not read as an answer refuses). Its number is 1 when the question
/// was waiting.
pub fn served_answer(handle: i64, number: i64, answer: &[u8]) -> Vec<u8> {
    let waiting = server(handle).and_then(|s| held(&s.waiting).remove(&number));
    let Some(Waiting::Question(kind, reply)) = waiting else { return frame(EXITED, 0, "", &[], &[]) };
    if let Ok(answered) = answer_of(kind, &mut Cells { rest: answer }) {
        let _ = reply.send(answered);
    }
    frame(EXITED, 1, "", &[], &[])
}

/// Sends this response for the request `number` of the server `handle`, in
/// place of the handler's. Its number is 1 when the request was waiting.
pub fn served_respond(handle: i64, number: i64, status: i64, header_names: &[String], header_values: &[String], body: &[u8]) -> Vec<u8> {
    let pairs: Vec<(String, String)> = header_names.iter().cloned().zip(header_values.iter().cloned()).collect();
    let (Ok(status), Ok(headers)) = (http::StatusCode::from_u16(u16::try_from(status).unwrap_or(0)), header_map(&pairs)) else {
        return not_started("the response has no status from 100 to 999, or a header that is not one".to_string());
    };
    let waiting = server(handle).and_then(|s| held(&s.waiting).remove(&number));
    let Some(Waiting::Request(reply)) = waiting else { return frame(EXITED, 0, "", &[], &[]) };
    let mut response = http::Response::new(whole(Bytes::copy_from_slice(body)));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    let _ = reply.send(Decision::Respond(response));
    frame(EXITED, 1, "", &[], &[])
}

/// Hands the request `number` of the server `handle` to its handler. Its
/// number is 1 when the request was waiting.
pub fn served_pass(handle: i64, number: i64) -> Vec<u8> {
    let waiting = server(handle).and_then(|s| held(&s.waiting).remove(&number));
    let Some(Waiting::Request(reply)) = waiting else { return frame(EXITED, 0, "", &[], &[]) };
    let _ = reply.send(Decision::Pass);
    frame(EXITED, 1, "", &[], &[])
}

/// Stops the server `handle` taking connections; `served_next` then brings
/// its end.
pub fn served_stop(handle: i64) -> Vec<u8> {
    let found = server(handle);
    if let Some(s) = &found {
        s.stop.notify_one();
    }
    frame(EXITED, i64::from(found.is_some()), "", &[], &[])
}
