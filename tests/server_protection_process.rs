use hbb_common::{
    anyhow::{bail, Context, Result},
    message_proto::{IdPk, Message as PeerMessage, PublicKey, SignedId},
    protobuf::Message,
    rendezvous_proto::{
        register_pk_response, rendezvous_message, ConnType, ControlPermissions, NatType,
        OnlineRequest, PunchHoleRequest, RegisterPeer, RegisterPk, RegisterPkResponse,
        RelayResponse, RendezvousMessage, RequestRelay,
    },
    sodiumoxide::crypto::{secretbox, sign},
    tcp::{FramedStream, NonceMode, SessionRole},
    udp::FramedSocket,
};
use sqlx::{Connection, Row, SqliteConnection};
use std::{
    fs,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

struct ChildGuard {
    child: Child,
    temp_dir: PathBuf,
}

impl ChildGuard {
    fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self.child.try_wait()?)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !self.temp_dir.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.temp_dir);
        }
    }
}

fn unique_temp_dir(prefix: &str) -> Result<PathBuf> {
    let mut path = std::env::temp_dir();
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    path.push(format!("{prefix}-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn pick_hbbs_port_candidate() -> Result<u16> {
    for _ in 0..64 {
        let main = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let port = main.local_addr()?.port();
        if port <= 1024 || port >= (u16::MAX - 2) {
            continue;
        }
        if TcpListener::bind((Ipv4Addr::UNSPECIFIED, port - 1)).is_ok()
            && TcpListener::bind((Ipv4Addr::UNSPECIFIED, port + 2)).is_ok()
            && UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        {
            return Ok(port);
        }
    }
    bail!("failed to find hbbs port triplet");
}

fn pick_hbbr_port_candidate() -> Result<u16> {
    for _ in 0..64 {
        let main = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let port = main.local_addr()?.port();
        if port >= (u16::MAX - 2) {
            continue;
        }
        if TcpListener::bind((Ipv4Addr::UNSPECIFIED, port + 2)).is_ok() {
            return Ok(port);
        }
    }
    bail!("failed to find hbbr port pair");
}

fn wait_for_tcp_ready(child: &mut ChildGuard, addr: SocketAddr) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            Ok(_) => return Ok(()),
            Err(_) => {
                if let Some(status) = child.try_wait()? {
                    bail!("server exited before becoming ready: {status}");
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    bail!("timed out waiting for {addr} to accept connections");
}

fn find_bin_path(bin_env: &str, bin_name: &str) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(bin_env) {
        return Ok(PathBuf::from(path));
    }
    let mut path = std::env::current_exe()?;
    path.pop();
    path.pop();
    path.push(bin_name);
    #[cfg(windows)]
    path.set_extension("exe");
    if path.is_file() {
        return Ok(path);
    }
    bail!("missing cargo bin env and fallback binary path for {bin_name}");
}

fn spawn_server(
    bin_env: &str,
    bin_name: &str,
    args: &[String],
    current_dir: &Path,
    envs: &[(&str, &str)],
) -> Result<ChildGuard> {
    let bin = find_bin_path(bin_env, bin_name)?;
    let mut command = Command::new(bin);
    command
        .current_dir(current_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    let child = command.spawn()?;
    Ok(ChildGuard {
        child,
        temp_dir: current_dir.to_path_buf(),
    })
}

fn spawn_hbbs(key: &str) -> Result<(u16, ChildGuard)> {
    let mut last_err = None;
    for _ in 0..16 {
        let port = pick_hbbs_port_candidate()?;
        let temp_dir = unique_temp_dir("hbbs-process-test")?;
        match spawn_hbbs_in_dir_with_port(port, key, temp_dir, &[], false) {
            Ok(child) => return Ok((port, child)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| hbb_common::anyhow::anyhow!("failed to spawn hbbs")))
}

fn spawn_hbbs_in_dir(
    key: &str,
    temp_dir: PathBuf,
    envs: &[(&str, &str)],
) -> Result<(u16, ChildGuard)> {
    let mut last_err = None;
    for _ in 0..16 {
        let port = pick_hbbs_port_candidate()?;
        match spawn_hbbs_in_dir_with_port(port, key, temp_dir.clone(), envs, true) {
            Ok(child) => return Ok((port, child)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| hbb_common::anyhow::anyhow!("failed to spawn hbbs")))
}

fn spawn_hbbs_in_dir_with_port(
    port: u16,
    key: &str,
    temp_dir: PathBuf,
    envs: &[(&str, &str)],
    preserve_temp_dir_on_error: bool,
) -> Result<ChildGuard> {
    let args = vec![
        "--port".to_owned(),
        port.to_string(),
        "--key".to_owned(),
        key.to_owned(),
    ];
    let mut child_envs = vec![("TEST_HBBS", "no")];
    child_envs.extend_from_slice(envs);
    let mut child = spawn_server("CARGO_BIN_EXE_hbbs", "hbbs", &args, &temp_dir, &child_envs)?;
    if let Err(err) = wait_for_tcp_ready(
        &mut child,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port - 1),
    ) {
        if preserve_temp_dir_on_error {
            child.temp_dir = PathBuf::new();
        }
        return Err(err);
    }
    Ok(child)
}

fn spawn_hbbr(key: &str) -> Result<(u16, ChildGuard)> {
    let mut last_err = None;
    for _ in 0..16 {
        let port = pick_hbbr_port_candidate()?;
        let temp_dir = unique_temp_dir("hbbr-process-test")?;
        let args = vec![
            "--port".to_owned(),
            port.to_string(),
            "--key".to_owned(),
            key.to_owned(),
        ];
        let mut child = match spawn_server("CARGO_BIN_EXE_hbbr", "hbbr", &args, &temp_dir, &[]) {
            Ok(child) => child,
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        match wait_for_tcp_ready(
            &mut child,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        ) {
            Ok(()) => return Ok((port, child)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| hbb_common::anyhow::anyhow!("failed to spawn hbbr")))
}

fn admin_command(addr: SocketAddr, command: &str) -> Result<String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(command.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut out = String::new();
    stream.read_to_string(&mut out)?;
    Ok(out)
}

fn non_loopback_local_ip() -> Option<IpAddr> {
    match local_ip_address::local_ip() {
        Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

async fn send_online_request(addr: SocketAddr, key: &str) -> Result<Option<RendezvousMessage>> {
    let mut stream = FramedStream::new(addr, None, 1_500).await?;
    let mut message = RendezvousMessage::new();
    message.set_online_request(OnlineRequest {
        licence_key: key.to_owned(),
        ..Default::default()
    });
    stream.send(&message).await?;
    let response = match stream.next_timeout(1_000).await {
        Some(Ok(bytes)) => Some(RendezvousMessage::parse_from_bytes(&bytes)?),
        Some(Err(err)) => return Err(err.into()),
        None => None,
    };
    Ok(response)
}

async fn send_register_pk(
    addr: SocketAddr,
    id: &str,
    key: &str,
) -> Result<Option<RendezvousMessage>> {
    let mut socket = FramedSocket::new((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let mut message = RendezvousMessage::new();
    message.set_register_pk(RegisterPk {
        id: id.to_owned(),
        uuid: vec![1, 2, 3, 4].into(),
        pk: vec![9, 8, 7, 6].into(),
        licence_key: key.to_owned(),
        ..Default::default()
    });
    socket.send(&message, addr).await?;
    let response = match socket.next_timeout(1_000).await {
        Some(Ok((bytes, _))) => Some(RendezvousMessage::parse_from_bytes(&bytes)?),
        Some(Err(err)) => return Err(err),
        None => None,
    };
    Ok(response)
}

async fn send_relay_request_on_stream(
    stream: &mut FramedStream,
    id: &str,
    uuid: &str,
    key: &str,
) -> Result<Option<RendezvousMessage>> {
    let mut message = RendezvousMessage::new();
    message.set_request_relay(RequestRelay {
        id: id.to_owned(),
        uuid: uuid.to_owned(),
        licence_key: key.to_owned(),
        ..Default::default()
    });
    stream.send(&message).await?;
    let response = match stream.next_timeout(1_000).await {
        Some(Ok(bytes)) => Some(RendezvousMessage::parse_from_bytes(&bytes)?),
        Some(Err(err)) => return Err(err.into()),
        None => None,
    };
    Ok(response)
}

async fn send_relay_request(addr: SocketAddr, key: &str) -> Result<Option<RendezvousMessage>> {
    let mut stream = FramedStream::new(addr, None, 1_500).await?;
    send_relay_request_on_stream(&mut stream, "peer-a", "relay-test-uuid", key).await
}

async fn send_punch_hole_request_on_stream(
    stream: &mut FramedStream,
    id: &str,
    key: &str,
) -> Result<Option<RendezvousMessage>> {
    let mut message = RendezvousMessage::new();
    message.set_punch_hole_request(PunchHoleRequest {
        id: id.to_owned(),
        licence_key: key.to_owned(),
        ..Default::default()
    });
    stream.send(&message).await?;
    let response = match stream.next_timeout(1_000).await {
        Some(Ok(bytes)) => Some(RendezvousMessage::parse_from_bytes(&bytes)?),
        Some(Err(err)) => return Err(err.into()),
        None => None,
    };
    Ok(response)
}

fn runtime() -> Result<hbb_common::tokio::runtime::Runtime> {
    Ok(hbb_common::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

async fn registered_host(
    addr: SocketAddr,
    id: &str,
    key: &str,
) -> Result<(FramedSocket, sign::PublicKey)> {
    let mut socket = FramedSocket::new((Ipv4Addr::LOCALHOST, 0)).await?;
    let (pk, _sk) = sign::gen_keypair();
    let mut message = RendezvousMessage::new();
    message.set_register_pk(RegisterPk {
        id: id.to_owned(),
        uuid: vec![1; 16].into(),
        pk: pk.0.to_vec().into(),
        licence_key: key.to_owned(),
        ..Default::default()
    });
    socket.send(&message, addr).await?;
    let response = next_host_message(&mut socket).await?;
    match response.union {
        Some(rendezvous_message::Union::RegisterPkResponse(response)) => {
            assert_eq!(response.result, register_pk_response::Result::OK.into());
        }
        other => bail!("unexpected public-key registration response: {other:?}"),
    }
    message.set_register_peer(RegisterPeer {
        id: id.to_owned(),
        licence_key: key.to_owned(),
        ..Default::default()
    });
    socket.send(&message, addr).await?;
    match next_host_message(&mut socket).await?.union {
        Some(rendezvous_message::Union::RegisterPeerResponse(response)) => {
            assert!(!response.request_pk);
        }
        other => bail!("unexpected peer registration response: {other:?}"),
    }
    Ok((socket, pk))
}

async fn next_host_message(socket: &mut FramedSocket) -> Result<RendezvousMessage> {
    let (bytes, _addr) = socket
        .next_timeout(2_000)
        .await
        .context("timed out waiting for registered host message")??;
    Ok(RendezvousMessage::parse_from_bytes(&bytes)?)
}

fn check_lan_relay_route(client_force_relay: bool, server_force_relay: bool) -> Result<()> {
    let relay_server = "127.0.0.1:26017";
    let temp_dir = unique_temp_dir("hbbs-lan-route-process-test")?;
    let (port, _child) = spawn_hbbs_in_dir(
        "server-key",
        temp_dir,
        &[
            ("RELAY-SERVERS", relay_server),
            ("MASK", "127.0.0.0/8"),
            ("LOCAL-IP", "127.0.0.1"),
            (
                "ALWAYS_USE_RELAY",
                if server_force_relay { "Y" } else { "N" },
            ),
        ],
    )?;
    runtime()?.block_on(async move {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let (mut host, _pk) = registered_host(addr, "lanhost01", "server-key").await?;
        let mut viewer = FramedStream::new(addr, None, 1_500).await?;
        let mut request = RendezvousMessage::new();
        request.set_punch_hole_request(PunchHoleRequest {
            id: "lanhost01".to_owned(),
            licence_key: "server-key".to_owned(),
            nat_type: NatType::ASYMMETRIC.into(),
            force_relay: client_force_relay,
            version: "2.0.5".to_owned(),
            ..Default::default()
        });
        viewer.send(&request).await?;
        let message = next_host_message(&mut host).await?;
        if client_force_relay || server_force_relay {
            match message.union {
                Some(rendezvous_message::Union::PunchHole(punch)) => {
                    assert!(
                        punch.force_relay,
                        "host must skip direct connection attempts"
                    );
                    assert_eq!(punch.nat_type, NatType::SYMMETRIC.into());
                    assert_eq!(
                        punch.relay_server, relay_server,
                        "keep the configured relay port"
                    );
                }
                other => bail!("forced LAN relay must not fetch a local address: {other:?}"),
            }
        } else {
            match message.union {
                Some(rendezvous_message::Union::FetchLocalAddr(local)) => {
                    assert_eq!(local.relay_server, relay_server);
                }
                other => bail!("normal LAN route must keep local address discovery: {other:?}"),
            }
        }
        Ok(())
    })
}

#[test]
fn hbbs_client_forced_relay_skips_lan_direct_route_process() -> Result<()> {
    check_lan_relay_route(true, false)
}

#[test]
fn hbbs_server_forced_relay_skips_lan_direct_route_process() -> Result<()> {
    check_lan_relay_route(false, true)
}

#[test]
fn hbbs_unforced_lan_route_keeps_local_address_discovery_process() -> Result<()> {
    check_lan_relay_route(false, false)
}

#[test]
fn hbbs_relay_signalling_preserves_permissions_and_signed_peer_identity_process() -> Result<()> {
    let (port, child) = spawn_hbbs("-")?;
    let key = fs::read_to_string(child.temp_dir.join("id_ed25519.pub"))?;
    let key_bytes = base64::decode(key.trim())?;
    let server_pk = sign::PublicKey::from_slice(&key_bytes).context("invalid server public key")?;
    runtime()?.block_on(async move {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let (mut host, host_pk) = registered_host(addr, "relayhost01", key.trim()).await?;
        let mut viewer = FramedStream::new(addr, None, 1_500).await?;
        let mut message = RendezvousMessage::new();
        let requested = RequestRelay {
            id: "relayhost01".to_owned(),
            uuid: "compatibility-relay-session".to_owned(),
            relay_server: "127.0.0.1:26017".to_owned(),
            secure: true,
            licence_key: key.trim().to_owned(),
            conn_type: ConnType::DEFAULT_CONN.into(),
            control_permissions: Some(ControlPermissions {
                permissions: 0x5555,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        message.set_request_relay(requested.clone());
        viewer.send(&message).await?;
        let forwarded = match next_host_message(&mut host).await?.union {
            Some(rendezvous_message::Union::RequestRelay(request)) => request,
            other => bail!("expected forwarded relay request: {other:?}"),
        };
        assert!(!forwarded.socket_addr.is_empty());
        let mut expected = requested;
        expected.socket_addr = forwarded.socket_addr.clone();
        assert_eq!(forwarded, expected);

        let mut host_reply = FramedStream::new(addr, None, 1_500).await?;
        let mut response = RelayResponse {
            socket_addr: forwarded.socket_addr,
            version: "2.0.5".to_owned(),
            uuid: forwarded.uuid,
            relay_server: forwarded.relay_server,
            ..Default::default()
        };
        response.set_id("relayhost01".to_owned());
        message.set_relay_response(response);
        host_reply.send(&message).await?;
        let bytes = viewer
            .next_timeout(2_000)
            .await
            .context("missing relay response")??;
        let response = match RendezvousMessage::parse_from_bytes(&bytes)?.union {
            Some(rendezvous_message::Union::RelayResponse(response)) => response,
            other => bail!("expected relay response: {other:?}"),
        };
        assert_eq!(response.uuid, "compatibility-relay-session");
        assert_eq!(response.relay_server, "127.0.0.1:26017");
        let signed = sign::verify(response.pk(), &server_pk)
            .map_err(|_| hbb_common::anyhow::anyhow!("invalid signed peer identity"))?;
        let id_pk = IdPk::parse_from_bytes(&signed)?;
        assert_eq!(id_pk.id, "relayhost01");
        assert_eq!(id_pk.pk.as_ref(), host_pk.0.as_slice());
        Ok(())
    })
}

fn check_encrypted_relay_stream(directional: bool) -> Result<()> {
    let ip =
        non_loopback_local_ip().context("TCP relay test needs a local non-loopback address")?;
    let (port, _child) = spawn_hbbr("server-key")?;
    runtime()?.block_on(async move {
        // Both endpoints initiate outgoing sockets. The host has no TCP listener.
        let addr = SocketAddr::new(ip, port);
        let mut viewer = FramedStream::new(addr, None, 2_000).await?;
        let mut host = FramedStream::new(addr, None, 2_000).await?;
        let mut request = RendezvousMessage::new();
        request.set_request_relay(RequestRelay {
            id: "relayhost01".to_owned(),
            uuid: "encrypted-relay-session".to_owned(),
            licence_key: "server-key".to_owned(),
            ..Default::default()
        });
        viewer.send(&request).await?;
        host.send(&request).await?;

        let (host_pk, host_sk) = sign::gen_keypair();
        let identity = IdPk {
            id: "relayhost01".to_owned(),
            pk: host_pk.0.to_vec().into(),
            secure_channel: if directional { 1 } else { 0 },
            ..Default::default()
        };
        let mut handshake = PeerMessage::new();
        handshake.set_signed_id(SignedId {
            id: sign::sign(&identity.write_to_bytes()?, &host_sk).into(),
            ..Default::default()
        });
        host.send(&handshake).await?;
        let received = viewer
            .next_timeout(2_000)
            .await
            .context("missing relayed signed identity")??;
        assert_eq!(received.as_ref(), handshake.write_to_bytes()?.as_slice());
        handshake.set_public_key(PublicKey {
            asymmetric_value: vec![7; 32].into(),
            symmetric_value: vec![8; 96].into(),
            ..Default::default()
        });
        viewer.send(&handshake).await?;
        let received = host
            .next_timeout(2_000)
            .await
            .context("missing relayed handshake proof")??;
        assert_eq!(received.as_ref(), handshake.write_to_bytes()?.as_slice());

        let key = secretbox::gen_key();
        viewer.set_key_with_mode(
            key.clone(),
            if directional {
                NonceMode::Directional(SessionRole::Viewer)
            } else {
                NonceMode::Legacy
            },
        );
        host.set_key_with_mode(
            key,
            if directional {
                NonceMode::Directional(SessionRole::Host)
            } else {
                NonceMode::Legacy
            },
        );

        let video_frame: Vec<u8> = (0..262_144).map(|i| (i % 251) as u8).collect();
        host.send_raw(video_frame.clone()).await?;
        let decoded = viewer
            .next_timeout(5_000)
            .await
            .context("missing relayed frame")??;
        assert_eq!(decoded.as_ref(), video_frame.as_slice());
        viewer.send_raw(b"viewer input bytes".to_vec()).await?;
        let decoded = host
            .next_timeout(2_000)
            .await
            .context("missing relayed input")??;
        assert_eq!(decoded.as_ref(), b"viewer input bytes");
        drop(viewer);
        let end = hbb_common::tokio::time::timeout(Duration::from_secs(2), host.next())
            .await
            .context("relay did not close after its peer disconnected")?;
        assert!(end.is_none(), "relay must close when its peer disconnects");
        Ok(())
    })
}

#[test]
fn hbbr_outbound_sockets_relay_legacy_encrypted_session_process() -> Result<()> {
    check_encrypted_relay_stream(false)
}

#[test]
fn hbbr_outbound_sockets_relay_directional_encrypted_session_process() -> Result<()> {
    check_encrypted_relay_stream(true)
}

#[test]
fn hbbr_concurrent_endpoints_pair_without_losing_sessions_process() -> Result<()> {
    let ip =
        non_loopback_local_ip().context("TCP relay test needs a local non-loopback address")?;
    let (port, _child) = spawn_hbbr("server-key")?;
    runtime()?.block_on(async move {
        let addr = SocketAddr::new(ip, port);
        let sessions = (0..16u8).map(|index| async move {
            let (mut viewer, mut host) = hbb_common::tokio::try_join!(
                FramedStream::new(addr, None, 2_000),
                FramedStream::new(addr, None, 2_000),
            )?;
            let mut request = RendezvousMessage::new();
            request.set_request_relay(RequestRelay {
                uuid: format!("concurrent-relay-session-{index}"),
                licence_key: "server-key".to_owned(),
                ..Default::default()
            });
            hbb_common::tokio::try_join!(viewer.send(&request), host.send(&request))?;
            let payload = vec![index; 4_096];
            host.send_raw(payload.clone()).await?;
            let received = viewer
                .next_timeout(3_000)
                .await
                .context("concurrent relay session lost its endpoint")??;
            assert_eq!(received.as_ref(), payload.as_slice());
            viewer.send_raw(vec![index]).await?;
            let received = host
                .next_timeout(2_000)
                .await
                .context("missing relay reply")??;
            assert_eq!(received.as_ref(), &[index]);
            Ok::<(), hbb_common::anyhow::Error>(())
        });
        for result in hbb_common::futures::future::join_all(sessions).await {
            result?;
        }
        Ok(())
    })
}

fn temp_db_path(dir: &Path) -> PathBuf {
    dir.join("db_v2.sqlite3")
}

async fn create_peer_schema_and_insert_stale_row(db_path: &Path, id: &str) -> Result<()> {
    if !db_path.exists() {
        fs::File::create(db_path)?;
    }
    let mut conn = SqliteConnection::connect(db_path.to_string_lossy().as_ref()).await?;
    sqlx::query(
        "
        create table if not exists peer (
            guid blob primary key not null,
            id varchar(100) not null,
            uuid blob not null,
            pk blob not null,
            created_at datetime not null default(current_timestamp),
            user blob,
            status tinyint,
            note varchar(300),
            info text not null
        ) without rowid;
        ",
    )
    .execute(&mut conn)
    .await?;
    sqlx::query("create unique index if not exists index_peer_id on peer (id);")
        .execute(&mut conn)
        .await?;
    sqlx::query("create index if not exists index_peer_created_at on peer (created_at);")
        .execute(&mut conn)
        .await?;
    sqlx::query(
        "insert into peer(guid, id, uuid, pk, created_at, info) values(?, ?, ?, ?, datetime('now', '-2 days'), ?)",
    )
    .bind(vec![0u8; 16])
    .bind(id)
    .bind(vec![1u8; 4])
    .bind(vec![2u8; 4])
    .bind("")
    .execute(&mut conn)
    .await?;
    Ok(())
}

async fn peer_exists(db_path: &Path, id: &str) -> Result<bool> {
    let mut conn = SqliteConnection::connect(db_path.to_string_lossy().as_ref()).await?;
    let row = sqlx::query("select count(*) from peer where id = ?")
        .bind(id)
        .fetch_one(&mut conn)
        .await?;
    let count: i64 = row.try_get(0)?;
    Ok(count > 0)
}

#[test]
fn hbbs_admin_protection_stats_reports_limits() -> Result<()> {
    let (port, _child) = spawn_hbbs("server-key")?;
    let output = admin_command(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port - 1),
        "ps",
    )?;
    assert!(output.contains("connections_per_ip_per_window="));
    assert!(output.contains("udp_packets_per_ip_per_window="));
    assert!(output.contains("trust_proxy_headers="));
    Ok(())
}

#[test]
fn hbbr_admin_protection_stats_reports_limits() -> Result<()> {
    let (port, _child) = spawn_hbbr("server-key")?;
    let output = admin_command(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port), "ps")?;
    assert!(output.contains("connections_per_ip_per_window="));
    assert!(output.contains("udp_packets_per_ip_per_window="));
    assert!(output.contains("trust_proxy_headers="));
    Ok(())
}

#[test]
fn hbbs_online_request_requires_configured_key_process() -> Result<()> {
    let Some(ip) = non_loopback_local_ip() else {
        eprintln!("skipping non-loopback hbbs auth process test: no non-loopback local IP");
        return Ok(());
    };
    let (port, _child) = spawn_hbbs("server-key")?;
    let addr = SocketAddr::new(ip, port - 1);

    let runtime = runtime()?;
    runtime.block_on(async move {
        let unauthorized = send_online_request(addr, "").await?;
        assert!(
            unauthorized.is_none(),
            "unauthorized online request unexpectedly received a response"
        );

        let authorized = send_online_request(addr, "server-key")
            .await?
            .context("authorized online request should receive a response")?;
        match authorized.union {
            Some(rendezvous_message::Union::OnlineResponse(response)) => {
                assert!(response.states.is_empty());
            }
            other => bail!("unexpected response to authorized online request: {other:?}"),
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    Ok(())
}

#[test]
fn hbbs_register_pk_requires_configured_key_process() -> Result<()> {
    let (port, _child) = spawn_hbbs("server-key")?;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let runtime = runtime()?;
    runtime.block_on(async move {
        let unauthorized = send_register_pk(addr, "peeruna1", "")
            .await?
            .context("unauthorized register_pk should receive a response")?;
        match unauthorized.union {
            Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result,
                ..
            })) => {
                assert_eq!(
                    result,
                    register_pk_response::Result::LICENSE_MISMATCH.into()
                );
            }
            other => bail!("unexpected response to unauthorized register_pk: {other:?}"),
        }

        let authorized = send_register_pk(addr, "peerauth1", "server-key")
            .await?
            .context("authorized register_pk should receive a response")?;
        match authorized.union {
            Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result,
                ..
            })) => {
                assert_eq!(result, register_pk_response::Result::OK.into());
            }
            other => bail!("unexpected response to authorized register_pk: {other:?}"),
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    Ok(())
}

#[test]
fn hbbr_request_relay_reports_key_mismatch_process() -> Result<()> {
    let Some(ip) = non_loopback_local_ip() else {
        eprintln!("skipping non-loopback hbbr auth process test: no non-loopback local IP");
        return Ok(());
    };
    let (port, _child) = spawn_hbbr("server-key")?;
    let addr = SocketAddr::new(ip, port);
    let runtime = runtime()?;
    runtime.block_on(async move {
        let response = send_relay_request(addr, "")
            .await?
            .context("relay key mismatch should receive a refusal response")?;
        match response.union {
            Some(rendezvous_message::Union::RelayResponse(response)) => {
                assert_eq!(response.refuse_reason, "Key mismatch");
            }
            other => bail!("unexpected response to unauthorized relay request: {other:?}"),
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    Ok(())
}

#[test]
fn hbbs_register_pk_reports_peer_limit_reached_process() -> Result<()> {
    let temp_dir = unique_temp_dir("hbbs-peer-limit-process-test")?;
    let db_path = temp_db_path(&temp_dir);
    let db_url = db_path.to_string_lossy().to_string();
    let (port, _child) = spawn_hbbs_in_dir(
        "server-key",
        temp_dir,
        &[
            ("DB_URL", db_url.as_str()),
            ("MAX_TOTAL_PEER_RECORDS", "1"),
            ("PEER_RECORD_RETENTION_DAYS", "3650"),
        ],
    )?;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let runtime = runtime()?;
    runtime.block_on(async move {
        let first = send_register_pk(addr, "limitpeer1", "server-key")
            .await?
            .context("first register_pk should receive a response")?;
        match first.union {
            Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result,
                ..
            })) => {
                assert_eq!(result, register_pk_response::Result::OK.into());
            }
            other => bail!("unexpected first register_pk response: {other:?}"),
        }

        let second = send_register_pk(addr, "limitpeer2", "server-key")
            .await?
            .context("second register_pk should receive a response")?;
        match second.union {
            Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result,
                ..
            })) => {
                assert_eq!(
                    result,
                    register_pk_response::Result::PEER_LIMIT_REACHED.into()
                );
            }
            other => bail!("unexpected second register_pk response: {other:?}"),
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    Ok(())
}

#[test]
fn hbbs_register_pk_prunes_stale_peer_before_enforcing_cap_process() -> Result<()> {
    let temp_dir = unique_temp_dir("hbbs-peer-retention-process-test")?;
    let db_path = temp_db_path(&temp_dir);
    let runtime = runtime()?;
    runtime.block_on(create_peer_schema_and_insert_stale_row(
        &db_path, "oldpeer1",
    ))?;
    let db_url = db_path.to_string_lossy().to_string();
    let (port, _child) = spawn_hbbs_in_dir(
        "server-key",
        temp_dir,
        &[
            ("DB_URL", db_url.as_str()),
            ("MAX_TOTAL_PEER_RECORDS", "1"),
            ("PEER_RECORD_RETENTION_DAYS", "1"),
        ],
    )?;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    runtime.block_on(async move {
        let response = send_register_pk(addr, "newpeer1", "server-key")
            .await?
            .context("register_pk should receive a response")?;
        match response.union {
            Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result,
                ..
            })) => {
                assert_eq!(result, register_pk_response::Result::OK.into());
            }
            other => bail!("unexpected register_pk response after stale prune: {other:?}"),
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    assert!(!runtime.block_on(peer_exists(&db_path, "oldpeer1"))?);
    assert!(runtime.block_on(peer_exists(&db_path, "newpeer1"))?);
    Ok(())
}

#[test]
fn hbbs_request_relay_fanout_limit_process() -> Result<()> {
    let temp_dir = unique_temp_dir("hbbs-relay-fanout-process-test")?;
    let (port, _child) = spawn_hbbs_in_dir(
        "server-key",
        temp_dir,
        &[
            ("FANOUT_WINDOW_SECONDS", "60"),
            ("MAX_RELAY_TARGETS_PER_IP_PER_WINDOW", "1"),
        ],
    )?;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let runtime = runtime()?;
    runtime.block_on(async move {
        let mut stream = FramedStream::new(addr, None, 1_500).await?;
        let first =
            send_relay_request_on_stream(&mut stream, "peer-a", "relay-a", "server-key").await?;
        assert!(
            first.is_none(),
            "first relay fan-out request should not be refused"
        );

        let second = send_relay_request_on_stream(&mut stream, "peer-b", "relay-b", "server-key")
            .await?
            .context("second relay fan-out request should receive a refusal")?;
        match second.union {
            Some(rendezvous_message::Union::RelayResponse(response)) => {
                assert_eq!(response.refuse_reason, "Too many distinct relay targets");
            }
            other => bail!("unexpected response to relay fan-out refusal: {other:?}"),
        }
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    Ok(())
}

#[test]
fn hbbs_tcp_punch_entries_prune_after_ttl_process() -> Result<()> {
    let temp_dir = unique_temp_dir("hbbs-tcp-punch-prune-process-test")?;
    let (port, _child) = spawn_hbbs_in_dir(
        "server-key",
        temp_dir,
        &[
            ("TCP_PUNCH_ENTRY_TTL_SECS", "1"),
            ("MAX_TCP_PUNCH_ENTRIES", "16"),
        ],
    )?;
    let udp_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let admin_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port - 1);
    let tcp_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let runtime = runtime()?;
    runtime.block_on(async {
        let response = send_register_pk(udp_addr, "target11", "server-key")
            .await?
            .context("register_pk should receive a response")?;
        match response.union {
            Some(rendezvous_message::Union::RegisterPkResponse(RegisterPkResponse {
                result,
                ..
            })) => {
                assert_eq!(result, register_pk_response::Result::OK.into());
            }
            other => bail!("unexpected register_pk response: {other:?}"),
        }

        let mut stream = FramedStream::new(tcp_addr, None, 1_500).await?;
        let response =
            send_punch_hole_request_on_stream(&mut stream, "target11", "server-key").await?;
        assert!(
            response.is_none(),
            "live punch-hole request should not receive an immediate response"
        );

        std::thread::sleep(Duration::from_millis(1_250));
        let stats = admin_command(admin_addr, "ps")?;
        assert!(
            stats.contains("tcp_punch_entries=0"),
            "unexpected protection stats: {stats}"
        );
        Ok::<(), hbb_common::anyhow::Error>(())
    })?;
    Ok(())
}
