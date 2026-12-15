//! The control socket's access rules (checklist F4, decision 34): a Unix socket only its owner can
//! reach, the UDP port opt-in and loopback only.
//!
//! - It answers on a Unix socket in a folder of mode 700, and the socket is 0600.
//! - It refuses a folder that group or others can enter, and leaves the path alone.
//! - It replaces a stale socket, and refuses (and keeps) anything else at the path.
//! - It removes its socket on stop.
//! - It refuses a UDP control port that is not loopback.
#![cfg(unix)]

use knox_frontdoor::{Config, Control, Door};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn folder(mode: u32) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!("kfd-ctl-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir(&d).unwrap();
    fs::set_permissions(&d, fs::Permissions::from_mode(mode)).unwrap();
    d
}

fn cfg(control: Control) -> Config {
    let mut cfg = Config::new("127.0.0.1:0".parse().unwrap(), vec!["127.0.0.1:9".parse().unwrap()]);
    cfg.control = Some(control);
    cfg
}

fn ask(path: &PathBuf, cmd: &str) -> String {
    let mut c = UnixStream::connect(path).unwrap();
    c.write_all(format!("{cmd}\n").as_bytes()).unwrap();
    c.shutdown(std::net::Shutdown::Write).unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn answers_on_an_owner_only_unix_socket_and_removes_it_on_stop() {
    let d = folder(0o700);
    let p = d.join("door.sock");
    let door = Door::start(cfg(Control::Unix(p.clone()))).unwrap();
    let m = fs::symlink_metadata(&p).unwrap();
    assert!(m.file_type().is_socket());
    assert_eq!(m.permissions().mode() & 0o777, 0o600, "the socket is owner read and write only");
    assert!(ask(&p, "stats").starts_with("KNOX FRONTDOOR | t="), "stats answers");
    assert!(ask(&p, "route 1 0").starts_with("error no live client"), "a command without a client is refused as before");
    // Two at once: each connection has its own answer.
    let (a, b) = (UnixStream::connect(&p).unwrap(), UnixStream::connect(&p).unwrap());
    for mut c in [a, b] {
        c.write_all(b"stats").unwrap();
        c.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("KNOX FRONTDOOR | t="), "without a line end, the end of stream ends the command");
    }
    door.stop();
    assert!(fs::symlink_metadata(&p).is_err(), "stop removes the socket");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn refuses_a_folder_that_group_or_others_can_enter() {
    for mode in [0o755, 0o750, 0o701, 0o770] {
        let d = folder(mode);
        let p = d.join("door.sock");
        let e = Door::start(cfg(Control::Unix(p.clone()))).err().expect("must refuse");
        assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{mode:o}: {e}");
        assert!(e.to_string().contains("chmod 700"), "{mode:o}: the refusal says what to do: {e}");
        assert!(fs::symlink_metadata(&p).is_err(), "{mode:o}: nothing is made at the path");
        fs::remove_dir_all(&d).unwrap();
    }
}

#[test]
fn replaces_a_stale_socket_and_leaves_anything_else_alone() {
    let d = folder(0o700);
    let p = d.join("door.sock");
    drop(UnixListener::bind(&p).unwrap()); // an earlier run's socket, its listener gone
    let door = Door::start(cfg(Control::Unix(p.clone()))).unwrap();
    assert!(ask(&p, "stats").starts_with("KNOX FRONTDOOR | t="));
    door.stop();

    fs::write(&p, b"not a socket").unwrap();
    let e = Door::start(cfg(Control::Unix(p.clone()))).err().expect("must refuse");
    assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{e}");
    assert_eq!(fs::read(&p).unwrap(), b"not a socket", "the file is left as it was");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn refuses_a_udp_control_port_that_is_not_loopback() {
    let e = Door::start(cfg(Control::Udp("0.0.0.0:0".parse().unwrap()))).err().expect("must refuse");
    assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e}");
    let door = Door::start(cfg(Control::Udp("127.0.0.1:0".parse().unwrap()))).unwrap();
    door.stop();
}
