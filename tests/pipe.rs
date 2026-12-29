//! A reader that stops early, such as `head`, is no error of Weir.

use std::io::Read;
use std::process::{Command, Stdio};

#[cfg(unix)]
#[test]
fn a_reader_can_stop_early() {
    let folder = std::env::temp_dir().join(format!("weir-pipe-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("s.sql"),
        "create table t (id int primary key, a int);",
    )
    .unwrap();
    // More than a pipe holds
    let queries = "select id from t where a = 1;\n".repeat(5000);
    std::fs::write(folder.join("q.sql"), queries).unwrap();
    let mut weir = Command::new(env!("CARGO_BIN_EXE_weir"))
        .args(["check", "--schema", "s.sql", "q.sql"])
        .current_dir(&folder)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0; 10];
    let mut out = weir.stdout.take().unwrap();
    out.read_exact(&mut first).unwrap();
    drop(out);
    let done = weir.wait_with_output().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(String::from_utf8_lossy(&done.stderr), "");
    assert_eq!(done.status.code(), Some(141));
}
