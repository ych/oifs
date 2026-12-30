//! Tests for the IPC transport hardening:
//! challenge-response authentication, socket/secret permissions and the
//! bounds on unauthenticated peers.

use oifs::ipc::{
    AuthCredential, IpcClient, IpcRequest, IpcResponse, IpcResponseData, MasterOrClient,
    SessionMode, bind_or_connect, get_socket_path, get_token_path, read_framed, write_framed,
};
use oifs::session::OifsSession;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

struct TestImage {
    path: String,
}

impl TestImage {
    fn new(name: &str) -> Self {
        let path = format!("target/{}_{}.img", name, std::process::id());
        if Path::new(&path).exists() {
            let _ = fs::remove_file(&path);
        }
        Self { path }
    }
}

impl Drop for TestImage {
    fn drop(&mut self) {
        if Path::new(&self.path).exists() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[test]
fn test_socket_and_token_are_owner_only() {
    let img = TestImage::new("test_sec18_socket_perms");
    let _master = OifsSession::open_ipc(&img.path, 10 * 1024 * 1024).expect("open ipc master");

    let socket_path = get_socket_path(&img.path);
    let token_path = get_token_path(&img.path);

    assert!(socket_path.exists(), "the socket must exist");
    assert!(token_path.exists(), "the session secret must exist");

    let socket_mode = fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        socket_mode, 0o600,
        "the socket must be owner-only: {socket_mode:o}"
    );

    let token_mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        token_mode, 0o600,
        "the secret must be owner-only: {token_mode:o}"
    );

    // The socket lives in a private directory, not in the world-writable /tmp.
    let parent = socket_path.parent().unwrap();
    let dir_mode = fs::metadata(parent).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        dir_mode, 0o700,
        "the socket directory must be private: {dir_mode:o}"
    );
}

#[test]
fn test_rendezvous_file_is_owner_only() {
    let img = TestImage::new("test_sec18_rendezvous_perms");
    let _master =
        OifsSession::open_network(&img.path, 10 * 1024 * 1024, None).expect("open network master");

    let rendezvous = oifs::ipc::get_master_info_path(&img.path);
    assert!(rendezvous.exists(), "the rendezvous file must exist");

    let mode = fs::metadata(&rendezvous).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o600,
        "the rendezvous file must be owner-only: {mode:o}"
    );

    // It carries the session secret, so the content must not be a bare
    // address any more.
    let content = fs::read_to_string(&rendezvous).unwrap();
    let info: oifs::ipc::MasterInfo = serde_json::from_str(&content).unwrap();
    assert_eq!(info.auth_token.len(), 64, "the secret must be published");
}

#[test]
fn test_client_rejects_a_master_that_cannot_prove_its_key() {
    let _img = TestImage::new("test_sec18_fake_master");

    // A "fake master" that answers the challenge with a wrong MAC.
    let _ = fs::remove_file("/tmp/oifs_fake_master_test.sock");
    let listener = std::os::unix::net::UnixListener::bind("/tmp/oifs_fake_master_test.sock")
        .expect("bind fake master");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // The client's challenge.
        let _ = read_framed::<_, IpcRequest>(&mut stream);
        let response = IpcResponse::Success(IpcResponseData::AuthChallenge {
            server_nonce: [7u8; 32],
            server_secret_mac: [0u8; 32],
            salt: [0u8; 16],
            encrypted: false,
            keyslot_blob: None,
        });
        let _ = write_framed(&mut stream, &response);
        // The client's answer, then a bogus verification.
        let _ = read_framed::<_, IpcRequest>(&mut stream);
        let bogus = IpcResponse::Success(IpcResponseData::AuthVerify {
            server_mac: [0u8; 32],
        });
        let _ = write_framed(&mut stream, &bogus);
    });

    let client = IpcClient::new(
        oifs::ipc::IpcStream::Unix(
            std::os::unix::net::UnixStream::connect("/tmp/oifs_fake_master_test.sock").unwrap(),
        ),
        std::path::PathBuf::from("/tmp/oifs_fake_master_test.sock"),
    );

    let err = client
        .authenticate(&AuthCredential::Secret([1u8; 32]))
        .expect_err("a fake master must be rejected");
    assert!(
        err.to_string().contains("failed to prove"),
        "unexpected error: {err}"
    );

    handle.join().unwrap();
    let _ = fs::remove_file("/tmp/oifs_fake_master_test.sock");
}

#[test]
fn test_unauthenticated_peer_cannot_read_data() {
    let img = TestImage::new("test_sec18_unauthenticated");
    let master = OifsSession::open_ipc(&img.path, 10 * 1024 * 1024).expect("open ipc master");
    let root = master.resolve_path(".").unwrap();
    let fid = master.create_file(root, "secret.txt").unwrap();
    master
        .write_data(fid, 0, b"top secret", oifs::disk::CompressionMode::Never)
        .unwrap();

    // A rogue peer that connects directly and skips the handshake.
    let socket_path = get_socket_path(&img.path);
    let mut stream = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
    write_framed(&mut stream, &IpcRequest::ReadData { inode_id: fid }).unwrap();
    let response: IpcResponse = read_framed(&mut stream).unwrap();
    match response {
        IpcResponse::Error(msg) => {
            assert!(
                msg.contains("Password required"),
                "unexpected error message: {msg}"
            );
        }
        other => panic!("an unauthenticated peer must not read data: {other:?}"),
    }
}

#[test]
fn test_client_authenticates_with_the_published_secret() {
    let img = TestImage::new("test_sec18_secret_auth");
    let _master = OifsSession::open_ipc(&img.path, 10 * 1024 * 1024).expect("open ipc master");

    // A second session becomes a client and must authenticate with the
    // secret published by the master.
    let client = OifsSession::open_ipc(&img.path, 0).expect("open ipc client");
    assert!(!client.is_direct());
    // The root inode is 0; the point is that the request is served at all.
    let root = client.resolve_path(".").unwrap();
    assert_eq!(root, 0);
}

#[test]
fn test_master_and_client_agree_on_the_session_secret() {
    let img = TestImage::new("test_sec18_secret_match");
    let _master = OifsSession::open_ipc(&img.path, 10 * 1024 * 1024).expect("open ipc master");

    // The client obtains the secret from the token file ...
    let token = fs::read(get_token_path(&img.path)).unwrap();
    assert_eq!(token.len(), 32);

    // ... and the master accepts a client that uses exactly that secret.
    match bind_or_connect(&img.path, &SessionMode::Local).expect("connect") {
        MasterOrClient::Client {
            stream,
            target_path,
            auth_secret,
        } => {
            let secret = auth_secret.expect("the master must publish a secret");
            let client = IpcClient::new(stream, target_path);
            client
                .authenticate(&AuthCredential::Secret(secret))
                .expect("authentication with the published secret must succeed");
        }
        MasterOrClient::Master(_) => panic!("expected to connect as a client"),
    }
}

#[test]
fn test_non_loopback_bind_requires_an_explicit_opt_in() {
    // The plain-TCP IPC master must not be exposed to other machines
    // by accident.
    assert!(oifs::ipc::is_loopback_bind("127.0.0.1:9050"));
    assert!(oifs::ipc::is_loopback_bind("127.0.0.1:0"));
    assert!(oifs::ipc::is_loopback_bind("[::1]:9050"));
    assert!(!oifs::ipc::is_loopback_bind("0.0.0.0:9050"));
    assert!(!oifs::ipc::is_loopback_bind("192.168.1.10:9050"));
    assert!(!oifs::ipc::is_loopback_bind(":9050"));

    // The CLI refuses such a bind without the explicit opt-in.
    let bin_path = env!("CARGO_BIN_EXE_oifs");
    let img = TestImage::new("test_sec10_bind");
    let output = std::process::Command::new(bin_path)
        .args([
            "--network",
            "--bind",
            "0.0.0.0:19050",
            "--image",
            &img.path,
            "ls",
        ])
        .output()
        .expect("run oifs");
    assert!(
        !output.status.success(),
        "a non-loopback bind must be refused without --allow-remote-ipc"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("allow-remote-ipc"),
        "the error should mention the opt-in flag: {stderr}"
    );
}

#[test]
fn test_session_event_channel_is_bounded() {
    let img = TestImage::new("test_sec30_bounded_events");
    let master = OifsSession::open_ipc(&img.path, 10 * 1024 * 1024).expect("open ipc master");
    let client = OifsSession::open_ipc(&img.path, 0).expect("open ipc client");
    assert!(!client.is_direct());

    let root = client.resolve_path(".").unwrap();
    let fid = client.create_file(root, "event_storm.bin").unwrap();
    client
        .write_data(fid, 0, b"payload", oifs::disk::CompressionMode::Never)
        .unwrap();

    // Generate more events than MAX_PENDING_SESSION_EVENTS without draining the receiver.
    let total_ops = oifs::ipc::MAX_PENDING_SESSION_EVENTS + 200;
    for _ in 0..total_ops {
        let _ = client.read_data(fid).unwrap();
    }

    // Drain the receiver and verify that at most MAX_PENDING_SESSION_EVENTS were buffered.
    let rx = master
        .take_event_receiver()
        .expect("master must have an event receiver");
    let mut buffered = 0usize;
    while rx.try_recv().is_ok() {
        buffered += 1;
    }
    assert_eq!(
        buffered,
        oifs::ipc::MAX_PENDING_SESSION_EVENTS,
        "event queue must cap at MAX_PENDING_SESSION_EVENTS ({})",
        oifs::ipc::MAX_PENDING_SESSION_EVENTS
    );
}

#[test]
fn repro_m11_ipc_slowloris_partial_frame_aborts_on_shutdown() {
    use std::io::Write;
    let img = TestImage::new("test_m11_slowloris_ipc");
    let master = OifsSession::open_with_mode(
        &img.path,
        4 * 1024 * 1024,
        SessionMode::Network { bind_addr: None },
        None,
        false,
    )
    .expect("open network ipc master");

    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let content = std::fs::read_to_string(&master_path).unwrap();
    let info: oifs::ipc::MasterInfo = serde_json::from_str(&content).unwrap();

    // Slowloris peer: sends only 2 of the 4 length-prefix bytes of an IPC frame, then stalls.
    let mut slow = std::net::TcpStream::connect(&info.addr).unwrap();
    slow.write_all(&[0x10, 0x00]).unwrap();
    slow.flush().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));

    let started = std::time::Instant::now();
    drop(master);
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "IpcServer::drop stalled for {elapsed:?} on a slowloris client"
    );
    drop(slow);
}

#[test]
fn test_e1_ipc_client_authenticates_with_rotated_and_secondary_keyslots() {
    use oifs::disk::DiskManager;
    use oifs::encryption::EncryptionCipher;
    use oifs::keyslot::Argon2Params;
    use oifs::storage::StorageMode;

    let img = TestImage::new("test_e1_ipc_keyslot");
    let fast = Argon2Params::new(512, 1, 1).unwrap();
    let pw1 = "IpcPrimaryPw#1";
    let pw2 = "IpcSecondaryPw#2";
    let pw3 = "IpcRotatedPw#3";

    // Create container with persisted custom Argon2id params + secondary slot, then rotate pw1 -> pw3
    {
        let dm = DiskManager::open_with_options_and_argon2(
            &img.path,
            4 * 1024 * 1024,
            Some(pw1),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast,
        )
        .unwrap();
        dm.add_password_keyslot(pw2, fast).unwrap();
        dm.change_password_with_params(pw1, pw3, fast).unwrap();
        dm.flush().unwrap();
    }

    let _master = OifsSession::open_with_mode(
        &img.path,
        0,
        SessionMode::Network { bind_addr: None },
        Some(pw3),
        false,
    )
    .expect("master opens encrypted keyslot image");

    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let content = fs::read_to_string(&master_path).unwrap();
    let info: oifs::ipc::MasterInfo = serde_json::from_str(&content).unwrap();

    let secret = oifs::ipc::decode_auth_token(&info.auth_token).expect("valid auth_token hex");

    // Old pw1 must fail IPC challenge-response auth
    let bad_stream = std::net::TcpStream::connect(&info.addr).unwrap();
    let bad_client = IpcClient::new(
        oifs::ipc::IpcStream::Tcp(bad_stream),
        std::path::PathBuf::from(&info.addr),
    );
    assert!(bad_client
        .authenticate(&AuthCredential::Password {
            password: pw1.to_string(),
            secret,
        })
        .is_err());

    // Both secondary slot pw2 and rotated slot pw3 must unwrap DEK via AuthChallenge::keyslot_blob
    for valid_pw in [pw2, pw3] {
        let stream = std::net::TcpStream::connect(&info.addr).unwrap();
        let client = IpcClient::new(
            oifs::ipc::IpcStream::Tcp(stream),
            std::path::PathBuf::from(&info.addr),
        );
        client
            .authenticate(&AuthCredential::Password {
                password: valid_pw.to_string(),
                secret,
            })
            .expect("client holding valid keyslot password must authenticate over IPC");
    }
}

#[test]
fn test_w1_ipc_unauthenticated_peer_cannot_harvest_keyslot_blob() {
    use oifs::disk::DiskManager;
    use oifs::encryption::EncryptionCipher;
    use oifs::keyslot::Argon2Params;
    use oifs::storage::StorageMode;

    let img = TestImage::new("test_w1_ipc_no_keyslot_leak");
    let fast = Argon2Params::new(512, 1, 1).unwrap();
    {
        let _dm = DiskManager::open_with_options_and_argon2(
            &img.path,
            4 * 1024 * 1024,
            Some("SecretPass123!"),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast,
        )
        .unwrap();
    }

    let _master = OifsSession::open_with_mode(
        &img.path,
        0,
        SessionMode::Network { bind_addr: None },
        Some("SecretPass123!"),
        false,
    )
    .unwrap();

    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let info: oifs::ipc::MasterInfo =
        serde_json::from_str(&fs::read_to_string(&master_path).unwrap()).unwrap();

    // Connect without possessing `info.auth_token` and send bogus `client_secret_mac`.
    let mut tcp = std::net::TcpStream::connect(&info.addr).unwrap();
    write_framed(
        &mut tcp,
        &IpcRequest::AuthChallenge {
            client_nonce: [0x11u8; 32],
            has_password: true,
            client_secret_mac: [0x22u8; 32],
        },
    )
    .unwrap();
    let resp: IpcResponse = read_framed(&mut tcp).unwrap();
    match resp {
        IpcResponse::Error(msg) => {
            assert!(
                msg.contains("invalid session secret"),
                "expected invalid session secret error, got: {msg}"
            );
        }
        other => panic!("unauthenticated peer must not receive keyslot_blob or salt: {other:?}"),
    }
}

#[test]
fn test_w1_ipc_client_rejects_rogue_master_before_sending_password_mac() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let received_second_frame = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let second_clone = std::sync::Arc::clone(&received_second_frame);

    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _: IpcRequest = read_framed(&mut stream).unwrap();
        // Fake master tries to act as an offline password oracle by clearing `keyslot_blob`,
        // flipping `encrypted = true`, and supplying a bogus `server_secret_mac`.
        let rogue_chal = IpcResponse::Success(IpcResponseData::AuthChallenge {
            server_nonce: [9u8; 32],
            server_secret_mac: [0u8; 32],
            salt: [0x44u8; 16],
            encrypted: true,
            keyslot_blob: None,
        });
        let _ = write_framed(&mut stream, &rogue_chal);
        if read_framed::<_, IpcRequest>(&mut stream).is_ok() {
            second_clone.store(true, std::sync::atomic::Ordering::Release);
        }
    });

    let stream = std::net::TcpStream::connect(addr).unwrap();
    let client = IpcClient::new(
        oifs::ipc::IpcStream::Tcp(stream),
        std::path::PathBuf::from(addr.to_string()),
    );
    let err = client
        .authenticate(&AuthCredential::Password {
            password: "VictimPassword!".to_string(),
            secret: [0xAAu8; 32],
        })
        .expect_err("rogue master must be rejected before client sends password MAC");
    assert!(
        err.to_string().contains("failed to prove"),
        "unexpected error: {err}"
    );
    handle.join().unwrap();
    assert!(
        !received_second_frame.load(std::sync::atomic::Ordering::Acquire),
        "client must abort BEFORE sending AuthResponse (password MAC) to rogue master"
    );
}

#[test]
fn test_w1_ipc_encrypted_client_without_session_secret_rejected() {
    use oifs::disk::DiskManager;
    use oifs::encryption::EncryptionCipher;
    use oifs::keyslot::Argon2Params;
    use oifs::storage::StorageMode;

    let img = TestImage::new("test_w1_ipc_wrong_secret_pw");
    let fast = Argon2Params::new(512, 1, 1).unwrap();
    let pw = "CorrectPassword#99";
    {
        let _dm = DiskManager::open_with_options_and_argon2(
            &img.path,
            4 * 1024 * 1024,
            Some(pw),
            false,
            StorageMode::Mmap,
            EncryptionCipher::Aes256Gcm,
            fast,
        )
        .unwrap();
    }

    let _master = OifsSession::open_with_mode(
        &img.path,
        0,
        SessionMode::Network { bind_addr: None },
        Some(pw),
        false,
    )
    .unwrap();

    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let info: oifs::ipc::MasterInfo =
        serde_json::from_str(&fs::read_to_string(&master_path).unwrap()).unwrap();

    let stream = std::net::TcpStream::connect(&info.addr).unwrap();
    let client = IpcClient::new(
        oifs::ipc::IpcStream::Tcp(stream),
        std::path::PathBuf::from(&info.addr),
    );
    assert!(
        client
            .authenticate(&AuthCredential::Password {
                password: pw.to_string(),
                secret: [0x55u8; 32],
            })
            .is_err(),
        "valid password without valid session secret must be rejected"
    );
}

#[test]
fn test_w1_ipc_server_survives_aborted_tcp_rst_burst() {
    use std::os::unix::io::AsRawFd;

    let img = TestImage::new("test_w1_ipc_rst_survive");
    let master = OifsSession::open_network(&img.path, 4 * 1024 * 1024, None).unwrap();
    let root = master.resolve_path(".").unwrap();
    let fid = master.create_file(root, "alive.txt").unwrap();
    master
        .write_data(fid, 0, b"still-serving", oifs::disk::CompressionMode::Never)
        .unwrap();

    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let info: oifs::ipc::MasterInfo =
        serde_json::from_str(&fs::read_to_string(&master_path).unwrap()).unwrap();

    // Send a burst of immediate TCP RSTs (SO_LINGER { l_onoff = 1, l_linger = 0 }) to try to
    // trigger ECONNABORTED/ECONNRESET on the listener accept loop.
    for _ in 0..32 {
        if let Ok(s) = std::net::TcpStream::connect(&info.addr) {
            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            unsafe {
                libc::setsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&linger as *const libc::linger).cast(),
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                );
            }
            drop(s);
        }
    }

    let proxy = OifsSession::open_network(&img.path, 0, None)
        .expect("IPC server must still accept proxies after aborted TCP RST burst");
    assert!(!proxy.is_direct());
    assert_eq!(proxy.read_data(fid).unwrap(), b"still-serving");
}

#[test]
fn test_w2_ipc_pre_auth_ping_and_challenge_reject_oversized_frame_and_enforce_client_timeout() {
    use std::io::{Read, Write};

    // 1. `is_tcp_master_alive` must reject oversized Ping replies cleanly without multi-MiB reads.
    let ping_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ping_addr = ping_listener.local_addr().unwrap();
    let ping_srv = std::thread::spawn(move || {
        let (mut sock, _) = ping_listener.accept().unwrap();
        let mut len_buf = [0u8; 4];
        let _ = sock.read_exact(&mut len_buf);
        let req_len = u32::from_le_bytes(len_buf) as usize;
        let mut req_body = vec![0u8; req_len];
        let _ = sock.read_exact(&mut req_body);
        // Announce a 128 KiB frame (exceeds PRE_AUTH_MAX_FRAME_BYTES = 4096)
        let _ = sock.write_all(&(128u32 * 1024).to_le_bytes());
        let _ = sock.flush();
    });
    assert!(
        !oifs::ipc::is_tcp_master_alive(&ping_addr.to_string()),
        "oversized Ping reply must be rejected immediately"
    );
    ping_srv.join().unwrap();

    // 2. `IpcClient::new` must configure client socket timeouts and reject oversized AuthChallenge.
    let auth_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let auth_addr = auth_listener.local_addr().unwrap();
    let auth_srv = std::thread::spawn(move || {
        let (mut sock, _) = auth_listener.accept().unwrap();
        let mut len_buf = [0u8; 4];
        let _ = sock.read_exact(&mut len_buf);
        let req_len = u32::from_le_bytes(len_buf) as usize;
        let mut req_body = vec![0u8; req_len];
        let _ = sock.read_exact(&mut req_body);
        // Reply with a frame larger than CLIENT_AUTH_MAX_FRAME_BYTES (8192)
        let _ = sock.write_all(&((oifs::ipc::CLIENT_AUTH_MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        let _ = sock.flush();
    });

    let tcp = std::net::TcpStream::connect(auth_addr).unwrap();
    let client = IpcClient::new(
        oifs::ipc::IpcStream::Tcp(tcp),
        std::path::PathBuf::from("mock.master"),
    );
    let err = client
        .authenticate(&AuthCredential::Secret([0x11u8; 32]))
        .expect_err("oversized AuthChallenge reply must fail client auth");
    assert!(
        err.to_string().contains("exceeds size limit"),
        "unexpected error: {err}"
    );
    auth_srv.join().unwrap();

    // 3. Also assert `IpcClient::new` leaves non-None read/write timeouts on client stream.
    let t_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let t_addr = t_listener.local_addr().unwrap();
    let raw_tcp = std::net::TcpStream::connect(t_addr).unwrap();
    let inspected_tcp = raw_tcp.try_clone().unwrap();
    let _c = IpcClient::new(
        oifs::ipc::IpcStream::Tcp(raw_tcp),
        std::path::PathBuf::from("mock2.master"),
    );
    assert!(inspected_tcp.read_timeout().unwrap().is_some());
    assert!(inspected_tcp.write_timeout().unwrap().is_some());
}

#[test]
fn test_w3_ipc_master_file_rejects_permissive_mode_and_publishes_0600() {
    use std::os::unix::fs::PermissionsExt;

    let img = TestImage::new("test_w3_ipc_master_mode");
    let _master = OifsSession::open_network(&img.path, 4 * 1024 * 1024, None).unwrap();

    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let mode = fs::metadata(&master_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, ".master must be published with 0600");

    // Verify zero stale predictable tmp files are left behind beside `.master`.
    let parent = master_path.parent().unwrap();
    let leftovers: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .contains(".master.tmp.")
        })
        .collect();
    assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

    // Broaden `.master` permissions to 0644 -> `bind_or_connect` must NOT trust the
    // rendezvous file or return a `Client` authenticated with the `0644` token.
    fs::set_permissions(&master_path, fs::Permissions::from_mode(0o644)).unwrap();
    let res = oifs::ipc::bind_or_connect(&img.path, &SessionMode::Network { bind_addr: None });
    assert!(
        !matches!(res, Ok(oifs::ipc::MasterOrClient::Client { .. })),
        "0644 .master file must never be accepted as a valid client rendezvous target"
    );
}

#[test]
fn test_w3_ipc_pre_auth_retries_bounded_and_disconnects() {
    use oifs::ipc::{IpcRequest, IpcResponse, read_framed, write_framed};

    let img = TestImage::new("test_w3_ipc_preauth_retry");
    let _master = OifsSession::open_network(&img.path, 4 * 1024 * 1024, None).unwrap();
    let master_path = oifs::ipc::get_master_info_path(&img.path);
    let info: oifs::ipc::MasterInfo =
        serde_json::from_str(&fs::read_to_string(&master_path).unwrap()).unwrap();

    let mut sock = std::net::TcpStream::connect(&info.addr).unwrap();
    sock.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    sock.set_write_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();

    // Send unauthorized pre-auth requests in a tight loop; the server must cap failed
    // pre-auth attempts (MAX_PRE_AUTH_FAILURES = 3) and disconnect cleanly.
    let mut responses = 0usize;
    for _ in 0..10 {
        let req = IpcRequest::AuthChallenge {
            client_nonce: [0x12u8; 32],
            has_password: false,
            client_secret_mac: [0x34u8; 32],
        };
        if write_framed(&mut sock, &req).is_err() {
            break;
        }
        match read_framed::<_, IpcResponse>(&mut sock) {
            Ok(IpcResponse::Error(_)) => responses += 1,
            Ok(other) => panic!("unexpected pre-auth success response: {other:?}"),
            Err(_) => break,
        }
    }
    assert!(
        (1..=3).contains(&responses),
        "expected server to disconnect after at most 3 failed pre-auth attempts, got {responses}"
    );
}

#[test]
fn test_ipc_defragment_rejects_remote_output_path() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir
        .path()
        .join("defrag_output_path.img")
        .to_string_lossy()
        .into_owned();
    let master = OifsSession::open_network(&img_path, 4 * 1024 * 1024, None).unwrap();
    let root = master.resolve_path(".").unwrap();
    let fid = master.create_file(root, "data.bin").unwrap();
    master
        .write_data(fid, 0, b"defrag-payload", oifs::disk::CompressionMode::Never)
        .unwrap();

    let master_path = oifs::ipc::get_master_info_path(&img_path);
    let info: oifs::ipc::MasterInfo =
        serde_json::from_str(&fs::read_to_string(&master_path).unwrap()).unwrap();
    let secret = oifs::ipc::decode_auth_token(&info.auth_token).expect("valid auth_token hex");

    let tcp = std::net::TcpStream::connect(&info.addr).unwrap();
    let client = IpcClient::new(
        oifs::ipc::IpcStream::Tcp(tcp),
        std::path::PathBuf::from(&info.addr),
    );
    client
        .authenticate(&AuthCredential::Secret(secret))
        .expect("client auth succeeds");

    let forged_out = dir
        .path()
        .join("forged_defrag_out.img")
        .to_string_lossy()
        .into_owned();

    let err = client
        .send(&IpcRequest::Defragment {
            source_path: img_path.clone(),
            mode: oifs::disk::DefragMode::Safe,
            output_path: Some(forged_out.clone()),
        })
        .expect_err("remote IPC defragment must reject caller-supplied output_path");
    assert!(
        err.to_string().contains("output_path"),
        "unexpected error: {err}"
    );
    assert!(
        !Path::new(&forged_out).exists(),
        "forged output_path must never be created"
    );

    // `output_path: None` must still succeed via master-chosen private temp file.
    match client
        .send(&IpcRequest::Defragment {
            source_path: img_path,
            mode: oifs::disk::DefragMode::Safe,
            output_path: None,
        })
        .expect("safe defragment with output_path=None should succeed")
    {
        IpcResponseData::Defrag(_) => {}
        other => panic!("unexpected response: {other:?}"),
    }
    assert_eq!(master.read_data(fid).unwrap(), b"defrag-payload");
}
