// SPDX-License-Identifier: MIT OR Apache-2.0
//
// A guest's binds: a bind the guest asks for is decided by the program's
// policy, which may make it at another address, and the guest is told the
// address it asked for (#5197). Every other socket use, the implicit bind of
// a connect included, is asked through wasmtime's address check. Adapted
// from crates/almide-rt-core/src/wasmhost_bind_core.rs of almide/almide at
// 678184cf97. `include!`d into wasmhost_engine.rs, whose imports and types
// it shares.
//
// Four functions of wasmtime's own sockets are replaced: bind and the local
// address, for TCP and UDP, in WASI 0.2 and in 0.3. Each asks or tells the
// policy's side of it and leaves the socket to wasmtime's. Should a wasmtime
// rename what is replaced here, wasmtime's own bind runs: it asks the same
// policy through the address check, which refuses a bind it would have to
// move, so nothing is ever opened at an address the policy did not give.
//
// A WASI 0.2 connect's start is replaced too, so that its checks are asked
// before it returns (see `ask_ahead`).

/// What the policy decides about one socket use.
enum SocketReply {
    Deny,
    Allow,
    /// A bind, made at this address instead.
    BindAt(SocketAddr),
}

/// The [`SocketReply`] a policy function's answer stands for: kind (0
/// deny, 1 allow, 2 bind at the address and port). An address that is
/// none, or a port past 65535, denies.
fn socket_reply_of(kind: i64, address: &str, port: i64) -> SocketReply {
    let address = address.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>();
    match (kind, address, u16::try_from(port)) {
        (1, _, _) => SocketReply::Allow,
        (2, Ok(address), Ok(port)) => SocketReply::BindAt(SocketAddr::new(address, port)),
        _ => SocketReply::Deny,
    }
}

/// A bind made somewhere else than asked.
struct Moved {
    used: &'static str,
    at: SocketAddr,
    asked: SocketAddr,
}

/// The socket uses of one run: each asked of its policy, and the binds
/// the policy moved.
struct Binds {
    asker: Asker,
    /// Uses decided before wasmtime's address check reaches them, with
    /// whether each is allowed: binds decided and being made, and the
    /// checks of a WASI 0.2 connect asked ahead. wasmtime asks its address
    /// check about each once more, and is answered from here.
    decided: Mutex<Vec<(&'static str, SocketAddr, bool)>>,
    moved: Mutex<Vec<Moved>>,
}

impl Binds {
    fn new(asker: Asker) -> Binds {
        Binds { asker, decided: Mutex::default(), moved: Mutex::default() }
    }

    /// What was decided already about `used` at `at`, the latest first;
    /// each decision answers once.
    fn take_decided(&self, used: &'static str, at: SocketAddr) -> Option<bool> {
        let mut decided = held(&self.decided);
        let found = decided.iter().rposition(|&(u, a, _)| (u, a) == (used, at));
        found.map(|i| decided.remove(i).2)
    }

    /// wasmtime's address check. A use it makes itself (the implicit bind
    /// of a connect, a listen, a datagram) is allowed or not: there is no
    /// bind of the guest's to move.
    fn check(&self, used: &'static str, at: SocketAddr) -> Pin<Box<dyn Future<Output = bool> + Send + Sync>> {
        if let Some(allowed) = self.take_decided(used, at) {
            return Box::pin(async move { allowed });
        }
        let answer = self.asker.ask(Call::Socket(used, at));
        Box::pin(async move { matches!(answer.await, Ok(Answer::Socket(SocketReply::Allow))) })
    }

    /// Asks a WASI 0.2 connect's checks now, in wasmtime's order (the
    /// implicit bind of a socket not bound yet, then the connect), and keeps
    /// the answers for its address check. wasmtime asks them in the future
    /// of the connect, which finish-connect polls once: when an answer is
    /// still on its way, a guest whose libc reads that first "not yet" as a
    /// connection in progress (Rust's connect_timeout over wasi-libc) is
    /// never told the refusal, and believes it connected though nothing was
    /// opened. Asked here, before start-connect returns, the answers are in
    /// place by the first poll, and a refusal is the first poll's error.
    async fn ask_ahead(&self, implicit: Option<SocketAddr>, at: SocketAddr) {
        for (used, at) in implicit.map(|bind| ("TcpBind", bind)).into_iter().chain([("TcpConnect", at)]) {
            let allowed = matches!(self.asker.ask(Call::Socket(used, at)).await, Ok(Answer::Socket(SocketReply::Allow)));
            held(&self.decided).push((used, at, allowed));
            // wasmtime stops at the first refusal, and asks nothing more.
            if !allowed {
                break;
            }
        }
    }

    /// Where a bind the guest asks for is made; `None` is refused.
    async fn place(&self, used: &'static str, asked: SocketAddr) -> Option<SocketAddr> {
        match self.asker.ask(Call::Socket(used, asked)).await {
            Ok(Answer::Socket(SocketReply::Allow)) => Some(asked),
            Ok(Answer::Socket(SocketReply::BindAt(at))) => Some(at),
            _ => None,
        }
    }

    /// A bind asked for at `asked` was made, and is at `at`.
    fn made(&self, used: &'static str, asked: SocketAddr, placed: SocketAddr, at: SocketAddr) {
        let mut moved = held(&self.moved);
        moved.retain(|bind| (bind.used, bind.at) != (used, at));
        if placed != asked {
            moved.push(Moved { used, at, asked });
        }
    }

    /// The local address the guest is told for a socket at `local`: of a
    /// moved bind, or of a connection that came in through one, the
    /// address the guest asked for. What it left open is filled in as it
    /// would have been: port 0 is the port the socket got, and a
    /// connection on every address has the one it came to.
    fn told(&self, used: &'static str, local: SocketAddr, connected: bool) -> SocketAddr {
        let moved = held(&self.moved);
        let through = |bind: &&Moved| bind.used == used && bind.at.port() == local.port() && (bind.at.ip() == local.ip() || bind.at.ip().is_unspecified());
        let Some(Moved { asked, .. }) = moved.iter().rev().find(through) else { return local };
        let mut told = *asked;
        if told.port() == 0 {
            told.set_port(local.port());
        }
        if connected && told.ip().is_unspecified() {
            told.set_ip(local.ip());
        }
        told
    }
}

/// Replaces the bind and the local address of one kind of socket in one
/// version of WASI: the interface, its two functions, the use a bind is
/// asked as, the host trait and its methods, and the error's converter.
macro_rules! replace_binds {
    ($linker:ident, $interface:literal, $used:literal, $socket:ty, $host:path, $convert:path, $address:ty,
     $bind:literal => $bind_fn:ident($($network:ident: $network_ty:ty)?), $local:literal => $local_fn:ident, $remote_fn:ident) => {{
        use $convert as Errors;
        use $host as Sockets;
        let mut interface = $linker.instance($interface)?;
        interface.func_wrap_async($bind, |mut store: wasmtime::StoreContextMut<'_, ComponentCtx>, (this, $($network,)? address): (Resource<$socket>, $(Resource<$network_ty>,)? $address)| {
            Box::new(async move {
                let ctx = store.data_mut();
                let binds = ctx.binds.clone();
                let (rep, asked) = (this.rep(), SocketAddr::from(address));
                let placed = match &binds {
                    Some(binds) => binds.place($used, asked).await,
                    None => Some(asked),
                };
                let Some(placed) = placed else { return Ok((Err(ErrorCode::AccessDenied),)) };
                if let Some(binds) = &binds {
                    held(&binds.decided).push(($used, placed, true));
                }
                let bound = Sockets::$bind_fn(&mut ctx.sockets(), this, $($network,)? placed.into()).await;
                if let Some(binds) = &binds {
                    // Left when wasmtime refused the bind before its check.
                    binds.take_decided($used, placed);
                    if bound.is_ok() {
                        if let Ok(at) = Sockets::$local_fn(&mut ctx.sockets(), Resource::new_borrow(rep)) {
                            binds.made($used, asked, placed, at.into());
                        }
                    }
                }
                Ok((match bound {
                    Ok(()) => Ok(()),
                    Err(error) => Err(Errors::convert_error_code(&mut ctx.sockets(), error)?),
                },))
            })
        })?;
        interface.func_wrap($local, |mut store: wasmtime::StoreContextMut<'_, ComponentCtx>, (this,): (Resource<$socket>,)| {
            let ctx = store.data_mut();
            let rep = this.rep();
            match Sockets::$local_fn(&mut ctx.sockets(), this) {
                Ok(local) => {
                    let connected = Sockets::$remote_fn(&mut ctx.sockets(), Resource::new_borrow(rep)).is_ok();
                    let local = SocketAddr::from(local);
                    let told = ctx.binds.as_ref().map_or(local, |binds| binds.told($used, local, connected));
                    Ok((Ok(<$address>::from(told)),))
                }
                Err(error) => Ok((Err(Errors::convert_error_code(&mut ctx.sockets(), error)?),)),
            }
        })?;
    }};
}

/// Puts the policy's binds in place of wasmtime's.
fn guard_binds(linker: &mut ComponentLinker<ComponentCtx>, p3: bool) -> wasmtime::Result<()> {
    linker.allow_shadowing(true);
    if p3 {
        use wasmtime_wasi::p3::bindings::sockets::types::{self, ErrorCode, IpSocketAddress};
        replace_binds!(linker, "wasi:sockets/types@0.3.0", "TcpBind", types::TcpSocket, types::HostTcpSocket, types::Host, IpSocketAddress,
            "[method]tcp-socket.bind" => bind(), "[method]tcp-socket.get-local-address" => get_local_address, get_remote_address);
        replace_binds!(linker, "wasi:sockets/types@0.3.0", "UdpBind", types::UdpSocket, types::HostUdpSocket, types::Host, IpSocketAddress,
            "[method]udp-socket.bind" => bind(), "[method]udp-socket.get-local-address" => get_local_address, get_remote_address);
    } else {
        use wasmtime_wasi::p2::bindings::sockets::network::{self, ErrorCode, IpSocketAddress, Network};
        use wasmtime_wasi::p2::bindings::sockets::{tcp, udp};
        replace_binds!(linker, "wasi:sockets/tcp@0.2.12", "TcpBind", tcp::TcpSocket, tcp::HostTcpSocket, network::Host, IpSocketAddress,
            "[method]tcp-socket.start-bind" => start_bind(network: Network), "[method]tcp-socket.local-address" => local_address, remote_address);
        replace_binds!(linker, "wasi:sockets/udp@0.2.12", "UdpBind", udp::UdpSocket, udp::HostUdpSocket, network::Host, IpSocketAddress,
            "[method]udp-socket.start-bind" => start_bind(network: Network), "[method]udp-socket.local-address" => local_address, remote_address);
        guard_connect_p2(linker)?;
    }
    linker.allow_shadowing(false);
    Ok(())
}

/// Puts in place of WASI 0.2's start-connect one that asks the connect's
/// checks of the policy before it returns (`Binds::ask_ahead`), and then
/// starts wasmtime's own connect, whose address check takes those answers.
/// A connect wasmtime refuses before its checks (an address that is not
/// valid, a socket in the wrong state) asks nothing. WASI 0.3's connect
/// awaits its checks to the end, so it is left as it is.
fn guard_connect_p2(linker: &mut ComponentLinker<ComponentCtx>) -> wasmtime::Result<()> {
    use wasmtime_wasi::p2::bindings::sockets::network::{Host as Errors, IpAddressFamily, IpSocketAddress, Network};
    use wasmtime_wasi::p2::bindings::sockets::tcp::{HostTcpSocket as Sockets, TcpSocket};
    let mut interface = linker.instance("wasi:sockets/tcp@0.2.12")?;
    interface.func_wrap_async(
        "[method]tcp-socket.start-connect",
        |mut store: wasmtime::StoreContextMut<'_, ComponentCtx>, (this, network, remote): (Resource<TcpSocket>, Resource<Network>, IpSocketAddress)| {
            Box::new(async move {
                let ctx = store.data_mut();
                let rep = this.rep();
                let at = SocketAddr::from(remote);
                // Read before the connect starts, which moves the socket on.
                let bound = Sockets::local_address(&mut ctx.sockets(), Resource::new_borrow(rep)).is_ok();
                let family = Sockets::address_family(&mut ctx.sockets(), Resource::new_borrow(rep))?;
                let started = Sockets::start_connect(&mut ctx.sockets(), this, network, remote);
                if let (Ok(()), Some(binds)) = (&started, ctx.binds.clone()) {
                    let unspecified: IpAddr = match family {
                        IpAddressFamily::Ipv4 => std::net::Ipv4Addr::UNSPECIFIED.into(),
                        IpAddressFamily::Ipv6 => std::net::Ipv6Addr::UNSPECIFIED.into(),
                    };
                    binds.ask_ahead((!bound).then_some(SocketAddr::new(unspecified, 0)), at).await;
                }
                Ok((match started {
                    Ok(()) => Ok(()),
                    Err(error) => Err(Errors::convert_error_code(&mut ctx.sockets(), error)?),
                },))
            })
        },
    )?;
    Ok(())
}
