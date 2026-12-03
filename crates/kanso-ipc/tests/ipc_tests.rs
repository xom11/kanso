use std::fs;
use std::io::{BufReader, Cursor, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread;

use clap::Parser;
use kanso_ipc::{
    decode_line, discover_socket_path, encode_line, format_response, read_bounded_line, send_once,
    Event, IpcClient, IpcError, MsgArgs, MsgCommand, OutputInfo, Request, Response, WindowInfo,
    WorkspaceInfo, PROTOCOL_VERSION,
};

#[test]
fn request_response_event_json_round_trip() {
    let requests = vec![
        Request::GetVersion,
        Request::GetStatus,
        Request::GetOutputs,
        Request::GetWindows,
        Request::GetWorkspaces,
        Request::GetFocusedWindow,
        Request::FocusWindow { id: 42 },
        Request::CloseWindow { id: None },
        Request::CloseWindow { id: Some(7) },
        Request::SnapWindow {
            edge: "left".to_string(),
        },
        Request::ToggleMaximize,
        Request::ToggleFullscreen,
        Request::UnminimizeLast,
        Request::MruPingPong,
        Request::NextWindow,
        Request::PreviousWindow,
        Request::GoToWorkspace { workspace: 2 },
        Request::SendToWorkspace {
            workspace: 3,
            follow: true,
        },
        Request::SetOutputMode {
            mode: "external".to_string(),
        },
        Request::SetDpms { enabled: false },
        Request::SetCaffeine { enabled: None },
        Request::SetCaffeine {
            enabled: Some(true),
        },
        Request::Lock { skip_fade: false },
        Request::Lock { skip_fade: true },
        Request::LaunchApp {
            candidates: vec!["Brave".to_string(), "Brave Browser".to_string()],
            launch_mode: None,
        },
        Request::LaunchApp {
            candidates: vec!["Foot".to_string()],
            launch_mode: Some("confirm".to_string()),
        },
        Request::ReloadConfig,
        Request::Quit,
        Request::Subscribe,
    ];

    for req in requests {
        let line = encode_line(&req).unwrap();
        assert!(line.ends_with('\n'));
        let decoded: Request = decode_line(&line).unwrap();
        assert_eq!(decoded, req);
    }

    // Verify exact `"cmd"` wire tag, defaults, and unknown field rejection on both unit & struct Request variants.
    let raw_cmd = r#"{"cmd":"go_to_workspace","workspace":2}"#;
    assert_eq!(
        decode_line::<Request>(raw_cmd).unwrap(),
        Request::GoToWorkspace { workspace: 2 }
    );
    assert_eq!(
        decode_line::<Request>(r#"{"cmd":"lock"}"#).unwrap(),
        Request::Lock { skip_fade: false }
    );
    for bad_unit in [
        r#"{"cmd":"get_version","bogus":123}"#,
        r#"{"cmd":"get_status","bogus":123}"#,
        r#"{"cmd":"unminimize_last","bogus":123}"#,
        r#"{"cmd":"next_window","bogus":123}"#,
        r#"{"cmd":"previous_window","bogus":123}"#,
    ] {
        assert!(
            decode_line::<Request>(bad_unit).is_err(),
            "expected error for {bad_unit}"
        );
    }
    let unknown_struct_field = r#"{"cmd":"go_to_workspace","workspace":2,"bogus":123}"#;
    assert!(decode_line::<Request>(unknown_struct_field).is_err());
    assert!(decode_line::<Request>(r#"{"cmd":"lock","skip_fade":true,"bogus":1}"#).is_err());
    assert_eq!(
        decode_line::<Request>(r#"{"cmd":"launch_app","candidates":["Foot"]}"#).unwrap(),
        Request::LaunchApp {
            candidates: vec!["Foot".to_string()],
            launch_mode: None,
        }
    );
    assert!(
        decode_line::<Request>(r#"{"cmd":"launch_app","candidates":["Foot"],"bogus":1}"#).is_err()
    );

    let output = OutputInfo {
        name: "eDP-1".to_string(),
        width: 2880,
        height: 1800,
        refresh_mhz: 120_000,
        scale: 2.0,
        x: 0,
        y: 0,
        enabled: true,
        dpms_on: true,
        is_internal: true,
        focused: true,
    };
    let window = WindowInfo {
        id: 101,
        app_id: "foot".to_string(),
        title: "shell".to_string(),
        workspace: 1,
        output: Some("eDP-1".to_string()),
        x: 0,
        y: 0,
        width: 1440,
        height: 900,
        focused: true,
        maximized: false,
        fullscreen: false,
        minimized: false,
        always_on_top: false,
        is_xwayland: false,
    };
    let workspace = WorkspaceInfo {
        id: 1,
        name: "1".to_string(),
        focused: true,
        window_count: 1,
        output: Some("eDP-1".to_string()),
    };

    let responses = vec![
        Response::Ok,
        Response::Version {
            protocol_version: PROTOCOL_VERSION,
            kanso_version: "0.1.0".to_string(),
        },
        Response::Status {
            locked: false,
            dpms_on: true,
            caffeine: true,
            output_mode: "extend".to_string(),
        },
        Response::Outputs {
            outputs: vec![output.clone()],
        },
        Response::Windows {
            windows: vec![window.clone()],
        },
        Response::Workspaces {
            workspaces: vec![workspace],
        },
        Response::FocusedWindow {
            window: Some(window.clone()),
        },
        Response::Error {
            message: "unknown window".to_string(),
        },
    ];
    for resp in responses {
        let line = encode_line(&resp).unwrap();
        let decoded: Response = decode_line(&line).unwrap();
        assert_eq!(decoded, resp);
    }

    let events = vec![
        Event::WindowFocusChanged {
            id: Some(101),
            app_id: Some("foot".to_string()),
            title: Some("shell".to_string()),
        },
        Event::WindowOpened { window },
        Event::WindowClosed { id: 101 },
        Event::WorkspaceChanged {
            workspace: 2,
            previous: Some(1),
            output: Some("eDP-1".to_string()),
        },
        Event::OutputChanged {
            outputs: vec![output],
        },
        Event::OutputHotplugged {
            name: "DP-1".to_string(),
            is_internal: false,
            connected: true,
        },
        Event::LockStateChanged { locked: true },
        Event::ConfigReloaded {
            ok: false,
            error: Some("bad syntax".to_string()),
        },
        Event::CaffeineChanged { enabled: true },
        Event::LaunchConfirmPending {
            app: "Brave".to_string(),
            timeout_ms: 2000,
        },
    ];
    for ev in events {
        let line = encode_line(&ev).unwrap();
        let decoded: Event = decode_line(&line).unwrap();
        assert_eq!(decoded, ev);
    }
}

#[test]
fn socket_discovery_precedence_and_fallback_scan() {
    let dir = tempfile::Builder::new().prefix("cdisc").tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o700)).unwrap();
    }

    // 1. Explicit KANSO_SOCKET wins immediately.
    let explicit = discover_socket_path(
        Some("/tmp/custom-kanso.sock"),
        Some(dir.path()),
        Some("wayland-0"),
    );
    assert_eq!(explicit, Path::new("/tmp/custom-kanso.sock"));

    // 2. When primary doesn't exist and no other sockets exist, returns default wayland-0 path.
    let missing_default = discover_socket_path(None, Some(dir.path()), None);
    assert_eq!(missing_default, dir.path().join("kanso-wayland-0.sock"));

    // 3. Fallback scan discovers kanso-*.sock when expected WAYLAND_DISPLAY socket is absent.
    let fallback_sock = dir.path().join("kanso-wayland-1.sock");
    fs::write(&fallback_sock, "").unwrap();
    let discovered = discover_socket_path(None, Some(dir.path()), Some("wayland-9"));
    assert_eq!(discovered, fallback_sock);

    // 4. Primary socket takes precedence over other kanso-*.sock files when present.
    let primary_sock = dir.path().join("kanso-wayland-9.sock");
    fs::write(&primary_sock, "").unwrap();
    let exact = discover_socket_path(None, Some(dir.path()), Some("wayland-9"));
    assert_eq!(exact, primary_sock);
}

#[cfg(unix)]
#[test]
fn socket_discovery_rejects_symlinks_lax_dirs_and_path_traversal() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::Builder::new().prefix("csec").tempdir().unwrap();
    let target_dir = dir.path().join("real");
    fs::create_dir_all(&target_dir).unwrap();
    fs::set_permissions(&target_dir, PermissionsExt::from_mode(0o700)).unwrap();
    let target_sock = target_dir.join("kanso-wayland-0.sock");
    fs::write(&target_sock, "").unwrap();

    // Symlinked XDG_RUNTIME_DIR is rejected and falls back to per-UID directory.
    let link_dir = dir.path().join("link-runtime");
    symlink(&target_dir, &link_dir).unwrap();
    let from_symlink = discover_socket_path(None, Some(&link_dir), Some("wayland-0"));
    assert!(from_symlink.starts_with(kanso_ipc::fallback_runtime_dir()));

    // World/group-readable XDG_RUNTIME_DIR (0o755) is rejected and falls back to per-UID directory.
    let lax_dir = dir.path().join("lax-runtime");
    fs::create_dir_all(&lax_dir).unwrap();
    fs::set_permissions(&lax_dir, PermissionsExt::from_mode(0o755)).unwrap();
    fs::write(lax_dir.join("kanso-wayland-0.sock"), "").unwrap();
    let from_lax = discover_socket_path(None, Some(&lax_dir), Some("wayland-0"));
    assert!(from_lax.starts_with(kanso_ipc::fallback_runtime_dir()));

    // Symlinked socket inside an otherwise valid 0o700 dir is ignored.
    let secure_dir = dir.path().join("secure");
    fs::create_dir_all(&secure_dir).unwrap();
    fs::set_permissions(&secure_dir, PermissionsExt::from_mode(0o700)).unwrap();
    let symlinked_sock = secure_dir.join("kanso-wayland-0.sock");
    symlink(&target_sock, &symlinked_sock).unwrap();
    let real_fallback = secure_dir.join("kanso-wayland-1.sock");
    fs::write(&real_fallback, "").unwrap();
    let resolved = discover_socket_path(None, Some(&secure_dir), Some("wayland-0"));
    assert_eq!(resolved, real_fallback);

    // Path traversal in WAYLAND_DISPLAY is ignored cleanly.
    let clean_dir = dir.path().join("clean");
    fs::create_dir_all(&clean_dir).unwrap();
    fs::set_permissions(&clean_dir, PermissionsExt::from_mode(0o700)).unwrap();
    let traversal = discover_socket_path(None, Some(&clean_dir), Some("../evil"));
    assert_eq!(traversal, clean_dir.join("kanso-wayland-0.sock"));
}

#[test]
fn bounded_line_reader_enforces_limit_and_handles_crlf_and_eof() {
    let mut reader = BufReader::new(Cursor::new(b"hello\r\nworld"));
    assert_eq!(
        read_bounded_line(&mut reader, 64).unwrap(),
        Some("hello".to_string())
    );
    assert_eq!(
        read_bounded_line(&mut reader, 64).unwrap(),
        Some("world".to_string())
    );
    assert_eq!(read_bounded_line(&mut reader, 64).unwrap(), None);

    let mut oversized = BufReader::new(Cursor::new(b"1234567890\n"));
    let err = read_bounded_line(&mut oversized, 5).unwrap_err();
    assert!(matches!(err, IpcError::MessageTooLarge { limit: 5 }));
}

#[test]
fn unix_socket_round_trip_multiple_requests() {
    let dir = tempfile::Builder::new().prefix("ci").tempdir().unwrap();
    let sock_path = dir.path().join("kanso.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;

        while let Some(line) = read_bounded_line(&mut reader, 4096).unwrap() {
            let req: Request = decode_line(&line).unwrap();
            let resp = match req {
                Request::GetVersion => Response::Version {
                    protocol_version: PROTOCOL_VERSION,
                    kanso_version: "0.1.0-test".to_string(),
                },
                Request::GetWorkspaces => Response::Workspaces {
                    workspaces: vec![WorkspaceInfo {
                        id: 1,
                        name: "1".to_string(),
                        focused: true,
                        window_count: 2,
                        output: Some("eDP-1".to_string()),
                    }],
                },
                Request::MruPingPong => Response::Ok,
                Request::FocusWindow { id: 999 } => Response::Error {
                    message: "window 999 not found".to_string(),
                },
                other => Response::Error {
                    message: format!("unexpected request: {other:?}"),
                },
            };
            let encoded = encode_line(&resp).unwrap();
            writer.write_all(encoded.as_bytes()).unwrap();
            writer.flush().unwrap();
        }
    });

    let mut client = IpcClient::connect(&sock_path).unwrap();

    assert_eq!(
        client.send(&Request::GetVersion).unwrap(),
        Response::Version {
            protocol_version: PROTOCOL_VERSION,
            kanso_version: "0.1.0-test".to_string(),
        }
    );
    match client.send(&Request::GetWorkspaces).unwrap() {
        Response::Workspaces { workspaces } => {
            assert_eq!(workspaces.len(), 1);
            assert_eq!(workspaces[0].window_count, 2);
        }
        other => panic!("unexpected response: {other:?}"),
    }
    assert_eq!(client.send(&Request::MruPingPong).unwrap(), Response::Ok);
    assert_eq!(
        client.send(&Request::FocusWindow { id: 999 }).unwrap(),
        Response::Error {
            message: "window 999 not found".to_string(),
        }
    );

    drop(client);
    server.join().unwrap();
}

#[test]
fn unix_socket_send_once_helper() {
    let dir = tempfile::Builder::new().prefix("co").tempdir().unwrap();
    let sock_path = dir.path().join("once.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let line = read_bounded_line(&mut reader, 4096).unwrap().unwrap();
        let req: Request = decode_line(&line).unwrap();
        assert_eq!(req, Request::ReloadConfig);
        writer
            .write_all(encode_line(&Response::Ok).unwrap().as_bytes())
            .unwrap();
    });

    let resp = send_once(&sock_path, &Request::ReloadConfig).unwrap();
    assert_eq!(resp, Response::Ok);
    server.join().unwrap();
}

#[test]
fn unix_socket_event_subscription_streaming() {
    let dir = tempfile::Builder::new().prefix("cs").tempdir().unwrap();
    let sock_path = dir.path().join("events.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let expected_events = vec![
        Event::WindowFocusChanged {
            id: Some(5),
            app_id: Some("foot".to_string()),
            title: Some("zsh".to_string()),
        },
        Event::LockStateChanged { locked: true },
        Event::ConfigReloaded {
            ok: true,
            error: None,
        },
        Event::CaffeineChanged { enabled: false },
    ];
    let server_events = expected_events.clone();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;

        let line = read_bounded_line(&mut reader, 4096).unwrap().unwrap();
        let req: Request = decode_line(&line).unwrap();
        assert_eq!(req, Request::Subscribe);

        writer
            .write_all(encode_line(&Response::Ok).unwrap().as_bytes())
            .unwrap();
        writer.flush().unwrap();

        for ev in server_events {
            writer
                .write_all(encode_line(&ev).unwrap().as_bytes())
                .unwrap();
            writer.flush().unwrap();
        }
    });

    let client = IpcClient::connect(&sock_path).unwrap();
    let stream = client.subscribe().unwrap();
    let received: Vec<Event> = stream.collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(received, expected_events);

    server.join().unwrap();
}

#[test]
fn subscribe_server_error_is_propagated() {
    let dir = tempfile::Builder::new().prefix("ce").tempdir().unwrap();
    let sock_path = dir.path().join("err.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let _ = read_bounded_line(&mut reader, 4096).unwrap();
        let err = Response::Error {
            message: "subscriber limit reached".to_string(),
        };
        writer
            .write_all(encode_line(&err).unwrap().as_bytes())
            .unwrap();
    });

    let client = IpcClient::connect(&sock_path).unwrap();
    let err = client.subscribe().unwrap_err();
    assert!(matches!(err, IpcError::ServerError(msg) if msg == "subscriber limit reached"));

    server.join().unwrap();
}

#[test]
fn cli_msg_args_parse_all_subcommands_and_flags() {
    let args = MsgArgs::try_parse_from(["msg", "--json", "get-windows"]).unwrap();
    assert!(args.json);
    assert_eq!(args.to_request(), Request::GetWindows);

    // Global `--json` works after the subcommand too.
    let args_after =
        MsgArgs::try_parse_from(["msg", "send-to-workspace", "2", "--follow", "--json"]).unwrap();
    assert!(args_after.json);
    assert_eq!(
        args_after.to_request(),
        Request::SendToWorkspace {
            workspace: 2,
            follow: true
        }
    );

    let cases: &[(&[&str], Request)] = &[
        (&["msg", "get-version"], Request::GetVersion),
        (&["msg", "version"], Request::GetVersion),
        (&["msg", "get-status"], Request::GetStatus),
        (&["msg", "status"], Request::GetStatus),
        (&["msg", "outputs"], Request::GetOutputs),
        (&["msg", "workspaces"], Request::GetWorkspaces),
        (&["msg", "focused"], Request::GetFocusedWindow),
        (
            &["msg", "focus-window", "77"],
            Request::FocusWindow { id: 77 },
        ),
        (&["msg", "close-window"], Request::CloseWindow { id: None }),
        (
            &["msg", "close-window", "12"],
            Request::CloseWindow { id: Some(12) },
        ),
        (
            &["msg", "snap-window", "left"],
            Request::SnapWindow {
                edge: "left".to_string(),
            },
        ),
        (&["msg", "toggle-maximize"], Request::ToggleMaximize),
        (&["msg", "toggle-fullscreen"], Request::ToggleFullscreen),
        (&["msg", "unminimize-last"], Request::UnminimizeLast),
        (&["msg", "mru-ping-pong"], Request::MruPingPong),
        (&["msg", "next-window"], Request::NextWindow),
        (&["msg", "previous-window"], Request::PreviousWindow),
        (
            &["msg", "go-to-workspace", "4"],
            Request::GoToWorkspace { workspace: 4 },
        ),
        (
            &["msg", "set-output-mode", "external"],
            Request::SetOutputMode {
                mode: "external".to_string(),
            },
        ),
        (
            &["msg", "set-dpms", "off"],
            Request::SetDpms { enabled: false },
        ),
        (
            &["msg", "set-dpms", "on"],
            Request::SetDpms { enabled: true },
        ),
        (
            &["msg", "set-caffeine"],
            Request::SetCaffeine { enabled: None },
        ),
        (
            &["msg", "set-caffeine", "on"],
            Request::SetCaffeine {
                enabled: Some(true),
            },
        ),
        (&["msg", "lock"], Request::Lock { skip_fade: false }),
        (&["msg", "lock", "--now"], Request::Lock { skip_fade: true }),
        (
            &["msg", "launch-app", "Brave || Brave Browser"],
            Request::LaunchApp {
                candidates: vec!["Brave".to_string(), "Brave Browser".to_string()],
                launch_mode: None,
            },
        ),
        (
            &["msg", "launch-app", "  Brave ||  || Chrome ", "--confirm"],
            Request::LaunchApp {
                candidates: vec!["Brave".to_string(), "Chrome".to_string()],
                launch_mode: Some("confirm".to_string()),
            },
        ),
        (
            &["msg", "launch-app", "Foot", "--always"],
            Request::LaunchApp {
                candidates: vec!["Foot".to_string()],
                launch_mode: Some("always".to_string()),
            },
        ),
        (
            &["msg", "launch-app", "Firefox", "--never"],
            Request::LaunchApp {
                candidates: vec!["Firefox".to_string()],
                launch_mode: Some("never".to_string()),
            },
        ),
        (&["msg", "reload"], Request::ReloadConfig),
        (&["msg", "quit"], Request::Quit),
        (&["msg", "subscribe"], Request::Subscribe),
    ];

    for (argv, expected) in cases {
        let parsed = MsgArgs::try_parse_from(*argv)
            .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
        assert_eq!(&parsed.to_request(), expected);
    }

    assert!(MsgArgs::try_parse_from(["msg", "snap-window", "diagonal"]).is_err());
    assert!(MsgArgs::try_parse_from(["msg", "set-output-mode", "mirror"]).is_err());
    assert!(
        MsgArgs::try_parse_from(["msg", "launch-app", "Brave", "--always", "--never"]).is_err()
    );
    assert!(
        MsgArgs::try_parse_from(["msg", "launch-app", "Brave", "--confirm", "--always"]).is_err()
    );

    let args_with_sock =
        MsgArgs::try_parse_from(["msg", "--socket", "/tmp/c.sock", "get-version"]).unwrap();
    assert_eq!(args_with_sock.command, MsgCommand::GetVersion);
    assert_eq!(
        args_with_sock.socket.as_deref(),
        Some(Path::new("/tmp/c.sock"))
    );

    let ver_resp = Response::Version {
        protocol_version: PROTOCOL_VERSION,
        kanso_version: "0.1.0".to_string(),
    };
    assert_eq!(
        format_response(&ver_resp, false).unwrap(),
        "kanso 0.1.0 (ipc v1)"
    );
    assert!(format_response(&ver_resp, true)
        .unwrap()
        .contains("\"protocol_version\": 1"));

    let status_resp = Response::Status {
        locked: true,
        dpms_on: false,
        caffeine: true,
        output_mode: "external".to_string(),
    };
    assert_eq!(
        format_response(&status_resp, false).unwrap(),
        "locked=true dpms_on=false caffeine=true output_mode=external"
    );
    assert!(format_response(&status_resp, true)
        .unwrap()
        .contains("\"output_mode\": \"external\""));
}

#[test]
fn standalone_kanso_msg_cli_parses_subcommands_and_flags() {
    let parsed = MsgArgs::try_parse_standalone_from([
        "kanso-msg",
        "--json",
        "--socket",
        "/tmp/kanso-wayland-0.sock",
        "focus-window",
        "17",
    ])
    .unwrap();
    assert!(parsed.json);
    assert_eq!(
        parsed.socket.as_deref(),
        Some(Path::new("/tmp/kanso-wayland-0.sock"))
    );
    assert_eq!(parsed.to_request(), Request::FocusWindow { id: 17 });

    let status_cmd = MsgArgs::try_parse_standalone_from(["kanso-msg", "status"]).unwrap();
    assert_eq!(status_cmd.to_request(), Request::GetStatus);

    // Ensure standalone binary metadata exposes `--version` cleanly.
    let help_err = MsgArgs::try_parse_standalone_from(["kanso-msg", "--version"]).unwrap_err();
    assert_eq!(help_err.kind(), clap::error::ErrorKind::DisplayVersion);
    assert!(help_err.to_string().contains("kanso-msg"));
}
