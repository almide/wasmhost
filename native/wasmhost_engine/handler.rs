// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A wasi:http handler component, served one request at a time by the
// program: each request an instance from the pool, its handler called with
// the request, its response read whole. An instance the program lets serve
// one request after another waits between them; a request it serves asks its
// questions of that request's policy. The program's server takes the
// connection and reads the request; this only runs the handler. `include!`d
// into wasmhost_engine.rs, whose imports and types it shares.

/// A handler compiled and linked by `prepare_handler`, instantiated once per
/// request.
struct Handler {
    engine: Engine,
    pre: wasmtime_wasi_http::handler::ProxyPre<ComponentCtx>,
    settings: Settings,
    /// How many of its requests there may be at once.
    slots: usize,
    used: AtomicUsize,
    /// Whether an instance serves one request after another.
    reuse: bool,
    /// The instances waiting for their next request.
    idle: Mutex<Vec<Live>>,
}

/// An instance of a handler, with the channel its questions go on.
struct Live {
    store: Store<ComponentCtx>,
    proxy: wasmtime_wasi_http::handler::Proxy,
    asker: Asker,
    /// The program's two switches it was made with (sockets, lookups).
    net: (bool, bool),
}

/// The instance a request is served by: one that waited, or one to make.
enum Instance {
    Waited(Live),
    Made(Given, Asker),
}

/// At most this many instances wait for a request at once.
const IDLE: usize = 256;

impl Handler {
    /// An instance made with these switches that is waiting, if any.
    fn waiting(&self, net: (bool, bool)) -> Option<Live> {
        if !self.reuse {
            return None;
        }
        let mut idle = held(&self.idle);
        let found = idle.iter().rposition(|live| live.net == net)?;
        Some(idle.swap_remove(found))
    }

    fn wait(&self, live: Live) {
        let mut idle = held(&self.idle);
        if idle.len() < IDLE.min(self.slots) {
            idle.push(live);
        }
    }
}

impl Slotted for Handler {
    fn counted(&self) -> (&AtomicUsize, usize) {
        (&self.used, self.slots)
    }
}

/// The handlers of this process, by the handle `prepare_handler` gave.
static HANDLERS: LazyLock<RwLock<HashMap<i64, Arc<Handler>>>> = LazyLock::new(Default::default);

fn handler(handle: i64) -> Option<Arc<Handler>> {
    HANDLERS.read().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&handle).cloned()
}

/// WASI and wasi:http of both versions, with the program's lookups and binds
/// in place of wasmtime's own: a handler of either version may import the
/// interfaces of the other.
fn handler_linker(engine: &Engine) -> Result<ComponentLinker<ComponentCtx>, String> {
    let setup = |error: Error| format!("linker setup failed: {error}");
    let mut linker: ComponentLinker<ComponentCtx> = ComponentLinker::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(setup)?;
    wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(setup)?;
    wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker).map_err(setup)?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker).map_err(setup)?;
    for p3 in [false, true] {
        guard_lookups(&mut linker, p3).map_err(setup)?;
        guard_binds(&mut linker, p3).map_err(setup)?;
    }
    Ok(linker)
}

/// The component linked, with the handler it exports: `wasi:http/handler`
/// (0.3) or `wasi:http/incoming-handler` (0.2).
fn link_handler(engine: &Engine, code: &Code) -> Result<wasmtime_wasi_http::handler::ProxyPre<ComponentCtx>, String> {
    use wasmtime_wasi_http::handler::ProxyPre;
    let Code::Component(component) = code else {
        return Err("a core module exports no wasi:http handler; a handler is a component".to_string());
    };
    let exports: Vec<String> = component.component_type().exports(engine).map(|(name, _)| name.to_owned()).collect();
    let exported = |prefix: &str| exports.iter().any(|name| name.starts_with(prefix));
    let p3 = exported("wasi:http/handler@0.3");
    if !p3 && !exported("wasi:http/incoming-handler@0.2") {
        return Err("the component exports no wasi:http handler (wasi:http/handler@0.3 or wasi:http/incoming-handler@0.2)".to_string());
    }
    let cannot = |error: Error| format!("cannot instantiate: {error:#}");
    let pre = handler_linker(engine)?.instantiate_pre(component).map_err(cannot)?;
    if p3 {
        wasmtime_wasi_http::p3::bindings::ServicePre::new(pre).map(ProxyPre::P3).map_err(cannot)
    } else {
        wasmtime_wasi_http::p2::bindings::ProxyPre::new(pre).map(ProxyPre::P2).map_err(cannot)
    }
}

fn http_view(ctx: &mut ComponentCtx) -> WasiHttpCtxView<'_> {
    ctx.http()
}

/// The request as the handler is given it: a whole URL, `http`, with the
/// authority src/mod.almd chose, and the `Host` header it made sure of.
fn served_request(method: &str, authority: &str, target: &str, names: &[String], values: &[String], body: &[u8]) -> Result<http::Request<WasiBody>, String> {
    let method = http::Method::from_bytes(method.as_bytes()).map_err(|_| format!("'{method}' is not a method"))?;
    let uri = http::Uri::builder()
        .scheme("http")
        .authority(authority)
        .path_and_query(target)
        .build()
        .map_err(|_| format!("http://{authority}{target} is not a URL"))?;
    let pairs: Vec<(String, String)> = names.iter().cloned().zip(values.iter().cloned()).collect();
    let mut request = http::Request::new(whole(Bytes::copy_from_slice(body)));
    *request.method_mut() = method;
    *request.uri_mut() = uri;
    *request.version_mut() = http::Version::HTTP_11;
    *request.headers_mut() = header_map(&pairs).map_err(|error| error.to_string())?;
    Ok(request)
}

/// What came of one request: its response, read whole, or how the
/// handler's run ended without one.
type Served = Result<(http::response::Parts, Bytes), Reached>;

/// Why a run that started ended without a response.
fn no_response(error: Error) -> Reached {
    // The request outliving its deadline is the run's deadline.
    if error.downcast_ref::<wasmtime_wasi_http::handler::ExpirationError>().is_some() {
        return Ok(Err(Error::new(Trap::Interrupt)));
    }
    Ok(Err(error))
}

/// Runs one request through an instance of the handler, on the thread that
/// polls it, and reads the response whole while the instance runs. The
/// instance comes back when it may serve another request: it ended this one
/// with a response, read whole, and nothing went wrong.
async fn serve_one(h: &Handler, instance: Instance, net: (bool, bool), request: http::Request<WasiBody>, deadline: Deadline, usage: &Arc<Usage>) -> (Served, Option<Live>) {
    use wasmtime::AsContextMut;
    let mut live = match instance {
        Instance::Waited(mut live) => {
            live.store.data_mut().limits.count_into(usage);
            limit(&mut live.store, &h.settings, deadline);
            usage.guest_starts();
            live
        }
        Instance::Made(given, asker) => {
            let mut store = Store::new(&h.engine, component_ctx(given, &h.settings, usage));
            store.limiter(|ctx| &mut ctx.limits);
            limit(&mut store, &h.settings, deadline);
            usage.guest_starts();
            match h.pre.instantiate_async(&mut store).await {
                Ok(proxy) => Live { store, proxy, asker, net },
                Err(error) => return (Err(Err(not_instantiated(error))), None),
            }
        }
    };
    let (tx, mut rx) = futures_channel::oneshot::channel();
    let Live { store, proxy, .. } = &mut live;
    let call = match wasmtime_wasi_http::handler::Prepared::new(store.as_context_mut(), proxy, request, http_view, tx) {
        Ok(call) => call,
        // What the request was refused for is sent before the call fails.
        Err(error) => return (Err(no_response(rx.try_recv().ok().flatten().and_then(|sent| sent.err()).unwrap_or(error))), None),
    };
    let expiration = async move {
        match deadline.due {
            Some(due) => tokio::time::sleep_until(due.into()).await,
            None => std::future::pending().await,
        }
    };
    let ran = deadline
        .hold(store.run_concurrent(async move |accessor| {
            let respond = call.run(accessor, expiration);
            let read = async {
                let response = rx.await.map_err(|_| Error::msg("the handler gave no response"))??;
                let (parts, body) = response.into_parts();
                let body = body.collect().await.map_err(|error| Error::msg(format!("the response's body failed: {error}")))?;
                Ok::<_, Error>((parts, body.to_bytes()))
            };
            tokio::join!(respond, read)
        }))
        .await;
    match ran {
        Ok((Ok(true), Ok(response))) => (Ok(response), Some(live)),
        Ok((_, Ok(response))) => (Ok(response), None),
        Ok((Err(error), Err(_))) | Ok((Ok(_), Err(error))) | Err(error) => (Err(no_response(error)), None),
    }
}

/// A request's end as a frame: a response (kind 10, its status, what the
/// guest wrote, what it used, then the header names, the header values and
/// the body), or the run's end without one.
fn served_frame(served: Served, capture: Option<&Capture>, used: Used) -> Vec<u8> {
    let (parts, body) = match served {
        Ok(response) => response,
        Err(reached) => return end_frame(reached, capture, used),
    };
    let (out, err) = match capture {
        Some(capture) => (capture.out.contents().to_vec(), capture.err.contents().to_vec()),
        None => (Vec::new(), Vec::new()),
    };
    let mut f = ended_frame(RESPONDED, i64::from(parts.status.as_u16()), "", &out, &err, used);
    let headers = header_pairs(&parts.headers);
    texts(&mut f, &headers.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>());
    texts(&mut f, &headers.iter().map(|(_, value)| value.clone()).collect::<Vec<_>>());
    cell(&mut f, &body);
    f
}
