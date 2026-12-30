//! `scripts/install.sh`, which must never put a program in place that differs from the
//! code of the action. `curl` and `cargo` are stand-ins.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn program(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
}

/// Runs the script for an action at `place` whose code has the version `code`. There is a
/// release with a program that says it has the version `released`. Returns what the
/// installed program says, and the first URL that was asked.
fn install(name: &str, place: &str, code: &str, released: &str, intact: bool) -> (String, String) {
    let root = std::env::temp_dir().join(format!("weir-install-{name}-{}", std::process::id()));
    let action = root.join(place);
    std::fs::create_dir_all(&action).unwrap();
    let manifest = format!("[package]\nname = \"weir\"\nversion = \"{code}\"\n");
    std::fs::write(action.join("Cargo.toml"), manifest).unwrap();
    // The archive for whatever this computer is.
    program(
        &root.join("bin/curl"),
        "#!/bin/bash
while [ $# -gt 1 ]; do if [ \"$1\" = --output ]; then out=$2; fi; shift; done
echo \"$1\" >> \"$ROOT/asked\"
archive=$(basename \"$1\" .sha256); inside=${archive%.tar.gz}
case \"$1\" in */CO0Ki3/weir/releases/*) ;; *) exit 22 ;; esac
if ! [ -e \"$ROOT/$archive\" ]; then
  mkdir \"$ROOT/$inside\"; cp \"$ROOT/released\" \"$ROOT/$inside/weir\"
  tar -czf \"$ROOT/$archive\" -C \"$ROOT\" \"$inside\"
fi
case \"$1\" in
  *.sha256) cd \"$ROOT\"; if [ -n \"$INTACT\" ]; then shasum -a 256 \"$archive\"; else echo \"$(printf '0%.0s' {1..64})  $archive\"; fi > \"$out\" ;;
  *) cp \"$ROOT/$archive\" \"$out\" ;;
esac
",
    );
    program(
        &root.join("bin/cargo"),
        "#!/bin/bash
mkdir -p \"$RUNNER_TEMP/weir/release\"
printf '#!/bin/sh\\necho built\\n' > \"$RUNNER_TEMP/weir/release/weir\"
chmod +x \"$RUNNER_TEMP/weir/release/weir\"
",
    );
    program(
        &root.join("released"),
        &format!("#!/bin/sh\necho weir {released}\n"),
    );
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh");
    let done = Command::new("bash")
        .arg(script)
        .env("PATH", path)
        .env("ROOT", &root)
        .env("INTACT", if intact { "yes" } else { "" })
        .env("GITHUB_ACTION_PATH", &action)
        .env("RUNNER_TEMP", root.join("temp"))
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let installed = Command::new(root.join("temp/weir/release/weir"))
        .output()
        .unwrap();
    let asked = std::fs::read_to_string(root.join("asked")).unwrap_or_default();
    std::fs::remove_dir_all(&root).unwrap();
    (
        String::from_utf8(installed.stdout).unwrap().trim().into(),
        asked.lines().next().unwrap_or_default().into(),
    )
}

const RELEASED: &str = "work/_actions/CO0Ki3/weir/v1.2.3";

#[test]
fn a_release_is_downloaded() {
    let (installed, asked) = install("release", RELEASED, "1.2.3", "1.2.3", true);
    assert_eq!(installed, "weir 1.2.3");
    let from = "https://github.com/CO0Ki3/weir/releases/download/v1.2.3/weir-";
    assert!(asked.starts_with(from), "{asked}");
}

#[test]
fn code_without_a_release_is_built() {
    let master = "work/_actions/CO0Ki3/weir/master";
    let (installed, asked) = install("dev", master, "1.3.0-dev", "1.2.3", true);
    assert_eq!((installed.as_str(), asked.as_str()), ("built", ""));
    // A checkout can hold changes.
    let (installed, asked) = install("local", "work/weir/weir", "1.2.3", "1.2.3", true);
    assert_eq!((installed.as_str(), asked.as_str()), ("built", ""));
    // So can a fork.
    let fork = "work/_actions/someone/weir/v1.2.3";
    let (installed, asked) = install("fork", fork, "1.2.3", "1.2.3", true);
    assert_eq!(installed, "built");
    assert!(asked.contains("/someone/weir/"), "{asked}");
}

#[test]
fn a_wrong_download_is_not_used() {
    let (installed, _) = install("damaged", RELEASED, "1.2.3", "1.2.3", false);
    assert_eq!(installed, "built");
    let (installed, _) = install("other", RELEASED, "1.2.3", "1.2.2", true);
    assert_eq!(installed, "built");
}
