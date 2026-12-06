use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

#[test]
fn two_way_sync() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let (a, b) = (a.path().to_owned(), b.path().to_owned());

    fs::write(a.join("only_a.txt"), "a").unwrap();
    fs::write(b.join("only_b.txt"), "b").unwrap();
    fs::write(a.join(".gitignore"), "target/\n").unwrap();
    fs::create_dir(a.join("target")).unwrap();
    fs::write(a.join("target/big.o"), "ignored").unwrap();
    // Both sides changed `both.txt`; b's copy is newer, so it must win even though a is the server.
    fs::write(a.join("both.txt"), "old").unwrap();
    let f = fs::File::options()
        .write(true)
        .open(a.join("both.txt"))
        .unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    fs::write(b.join("both.txt"), "new").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (sa, sb) = (a.clone(), b.clone());
    thread::spawn(move || orbsync::run_session(&sa, listener.accept().unwrap().0, true));
    thread::spawn(move || orbsync::run_session(&sb, TcpStream::connect(addr).unwrap(), false));

    wait_until("initial union", || {
        read(&b.join("only_a.txt")).as_deref() == Some("a")
            && read(&a.join("only_b.txt")).as_deref() == Some("b")
            && read(&a.join("both.txt")).as_deref() == Some("new")
    });
    assert!(!b.join("target").exists(), "ignored directory was synced");

    // Live edits both ways, including a brand-new nested directory.
    fs::create_dir_all(a.join("src/deep")).unwrap();
    fs::write(a.join("src/deep/mod.rs"), "fn x() {}").unwrap();
    fs::write(b.join("only_a.txt"), "edited on b").unwrap();
    wait_until("live edits", || {
        read(&b.join("src/deep/mod.rs")).as_deref() == Some("fn x() {}")
            && read(&a.join("only_a.txt")).as_deref() == Some("edited on b")
    });

    // Rename and delete.
    fs::rename(a.join("src"), a.join("lib")).unwrap();
    fs::remove_file(b.join("only_b.txt")).unwrap();
    wait_until("rename and delete", || {
        read(&b.join("lib/deep/mod.rs")).is_some()
            && !b.join("src").exists()
            && !a.join("only_b.txt").exists()
    });

    // A burst of saves settles on the last one on both sides, with no echo flapping.
    for i in 0..50 {
        fs::write(a.join("hot.txt"), format!("v{i}")).unwrap();
    }
    wait_until("burst", || {
        read(&b.join("hot.txt")).as_deref() == Some("v49")
    });
    thread::sleep(Duration::from_millis(300));
    assert_eq!(read(&a.join("hot.txt")).as_deref(), Some("v49"));
    assert_eq!(read(&b.join("hot.txt")).as_deref(), Some("v49"));
}
