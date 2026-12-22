#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn stub(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

const RELEASE: &str = "#!/bin/sh\n[ \"$1\" = --version ] && echo 'tandem 1.2.3'\n";

fn stub_archive(dir: &Path, binary: &str, mode: &str) {
    stub(
        dir,
        "tar",
        &format!(
            r#"
        mkdir -p "$4/tandem/1.2.3/bin"
        bin="$4/tandem/1.2.3/bin/tandem"
        cat > "$bin" <<'EOF'
{binary}EOF
        chmod {mode} "$bin""#
        ),
    );
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    stub(dir, "id", "echo 1000");
    stub(
        dir,
        "uname",
        r#"case "$1" in -s) echo Linux;; -m) echo x86_64;; esac"#,
    );
    stub(
        dir,
        "curl",
        r#"
        case "$*" in
            */latest) echo '{"tag_name": "v1.2.3"}' ;;
            */v1.2.3/tandem-1.2.3.x86_64_linux.bottle.tar.gz*) : ;;
            *) exit 1 ;;
        esac"#,
    );
    stub_archive(dir, RELEASE, "0755");
    stub(dir, "git", r#"for dest do :; done; mkdir "$dest""#);
    stub(
        dir,
        "cargo",
        r#"
        target=${CARGO_TARGET_DIR:-target}
        while [ "$#" -gt 0 ]; do
            if [ "$1" = --target-dir ]; then target=$2; break; fi
            shift
        done
        mkdir -p "$target/release"
        printf source > "$target/release/tandem"
        printf client > "$target/release/td""#,
    );
    tmp
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new("/bin/sh")
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .env("CARGO_TARGET_DIR", dir.join("custom target"))
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/install.sh"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn relative_prefix_release_alias_and_source_binaries_can_replace_each_other() {
    let tmp = fixture();
    let dir = tmp.path();
    let bin = dir.join("my bin");
    fs::create_dir(&bin).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    for mode in ["--version=v1.2.3", "--from-source", "--version=1.2.3"] {
        let output = run(dir, &["--prefix", "my bin", mode]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let source = mode == "--from-source";
        assert_eq!(bin.join("td").is_symlink(), !source);
        assert_eq!(
            fs::read(bin.join("td")).unwrap(),
            if source {
                b"client".as_slice()
            } else {
                RELEASE.as_bytes()
            }
        );
        assert_eq!(
            fs::read(bin.join("tandem")).unwrap(),
            if source {
                b"source".as_slice()
            } else {
                RELEASE.as_bytes()
            }
        );
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn installer_preserves_existing_binaries_when_downloaded_binary_fails_smoke_check() {
    for (binary, mode) in [("#!/bin/sh\nexit 1\n", "0755"), (RELEASE, "0644")] {
        let tmp = fixture();
        let dir = tmp.path();
        stub_archive(dir, binary, mode);
        let bin = dir.join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join("tandem"), b"existing tandem").unwrap();
        fs::write(bin.join("td"), b"existing td").unwrap();

        let output = run(dir, &["--prefix", "bin"]);
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{mode}: {message}");
        assert!(message.contains("--from-source"), "{mode}: {message}");
        assert_eq!(fs::read(bin.join("tandem")).unwrap(), b"existing tandem");
        assert_eq!(fs::read(bin.join("td")).unwrap(), b"existing td");
    }
}

#[test]
fn installer_rejects_missing_values_and_conflicting_modes_before_downloading() {
    let tmp = fixture();
    // Prevent any writes to a real system prefix even if flag validation regresses.
    for command in ["curl", "git", "sudo", "doas", "install", "ln"] {
        stub(tmp.path(), command, "exit 97");
    }
    for (args, expected) in [
        (vec!["--user", "--system"], "--user"),
        (vec!["--system", "--prefix", "bin"], "--prefix"),
        (vec!["--version="], "--version"),
        (vec!["--prefix="], "--prefix"),
        (vec!["--prefix", "--user"], "--prefix"),
        (vec!["--version", "--user"], "--version"),
        (vec!["--from-source", "--version", "v1.2.3"], "--version"),
    ] {
        let output = run(tmp.path(), &args);
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && message.contains(expected),
            "{args:?}: {message}"
        );
    }
}

#[test]
fn source_install_refuses_root_and_honors_user_destination() {
    let tmp = fixture();
    let dir = tmp.path();
    stub(dir, "id", "echo 0");
    let output = run(dir, &["--user", "--from-source"]);
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("root"));
    assert!(!dir.join("custom target").exists());
    stub(dir, "id", "echo 1000");
    let output = run(dir, &["--user", "--from-source"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(dir.join(".local/bin/td")).unwrap(), b"client");
}

#[test]
fn installer_does_not_copy_into_an_existing_td_directory() {
    let tmp = fixture();
    let bin = tmp.path().join(".local/bin");
    fs::create_dir_all(bin.join("td")).unwrap();
    let output = run(tmp.path(), &["--user"]);
    assert!(!output.status.success());
    assert!(!bin.join("td/tandem").exists());
    assert!(!bin.join("tandem").exists());
}
