// Minimal managed child for the offline update tests.
use std::{
    env,
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    process, thread,
    time::{Duration, Instant},
};

fn main() {
    let exe = env::current_exe().unwrap();
    let slot = exe
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let args: Vec<_> = env::args_os().skip(1).collect();
    assert_eq!(args[0], "--rustmaid-release-child-v1");
    if args[1] == "--version" {
        println!("rustmaid {}", if slot == "install" { "1.0.0" } else { "2.0.0" });
        return;
    }

    assert_eq!(args.len(), 4);
    assert_eq!(args[1], "--root");
    assert_eq!(args[3], "run");
    let root = PathBuf::from(&args[2]);
    assert_eq!(root.as_os_str(), env::var_os("PAGERMAID_ROOT").unwrap());
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".pagermaid-rust.lock"))
        .unwrap();
    lease
        .try_lock()
        .expect("the old process must release its actual instance lock");
    let trace = root.join("trace");
    let first = !trace.exists();
    writeln!(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&trace)
            .unwrap(),
        "{} {}",
        process::id(),
        slot
    )
    .unwrap();
    if first {
        let since = Instant::now();
        while !root.join("allow-handoff").is_file() {
            assert!(since.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(20));
        }
        process::exit(75);
    }
    if slot != "install" && root.join("reject-startup").exists() {
        process::exit(21);
    }
}
