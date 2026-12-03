use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Single-quote `path` for a POSIX shell, escaping `'` as `'\''`.
/// A leading `~/` (or a bare `~`) is left unquoted so the remote shell expands it.
fn quote_remote_path(path: &str) -> String {
    fn quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
    if path == "~" {
        return "~".to_string();
    }
    match path.strip_prefix("~/") {
        Some("") => "~/".to_string(),
        Some(rest) => format!("~/{}", quote(rest)),
        None => quote(path),
    }
}

/// Relative rsync exclude for `log_dir` when that directory is strictly inside
/// `local_dir`.
///
/// Both paths are canonicalized. The returned path uses `/` between normal
/// components (`logs`, `logs/nested`). Returns `None` when either path cannot
/// be canonicalized, when `log_dir` is not inside `local_dir`, or when the two
/// paths are the same directory. The result is never `"."` or empty.
pub fn log_exclude(local_dir: &Path, log_dir: &Path) -> Option<String> {
    let local = local_dir.canonicalize().ok()?;
    let log = log_dir.canonicalize().ok()?;
    let rel = log.strip_prefix(&local).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_string_lossy();
                if part.is_empty() || part == "." || part.contains('/') || part.contains('\\') {
                    return None;
                }
                parts.push(part.into_owned());
            }
            // `strip_prefix` of a directory against itself is empty. A `CurDir`
            // component would display as `.`, which must not be excluded.
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("/");
    if joined.is_empty() || joined == "." {
        None
    } else {
        Some(joined)
    }
}

/// Arguments for one `rsync` invocation. `args` is the full argv after the
/// `rsync` program name, in spawn order, including the source and destination.
pub struct RsyncSpec {
    pub source: PathBuf,
    pub destination: String,
    pub args: Vec<String>,
}

/// Build the rsync command that copies the contents of `local_dir` into
/// `user@host:remote_dir`.
///
/// `COPYFILE_DISABLE` is not an argument. [`sync_dir`] sets it on the child
/// process so macOS does not add AppleDouble files.
pub fn rsync_spec(
    user: &str,
    host: &str,
    local_dir: &Path,
    remote_dir: &str,
    delete: bool,
    exclude: Option<&str>,
) -> RsyncSpec {
    let source = with_trailing_slash(local_dir);
    let destination = format!("{user}@{host}:{}", quote_remote_path(remote_dir));
    let source_arg = source.as_os_str().to_string_lossy().into_owned();
    let mut args = vec![
        "-a".to_string(),
        "-z".to_string(),
        "-i".to_string(),
        "--partial".to_string(),
    ];
    if delete {
        args.push("--delete".to_string());
    }
    if let Some(rel) = exclude {
        args.push(format!("--exclude={rel}"));
    }
    args.push("-e".to_string());
    args.push("ssh".to_string());
    args.push(source_arg);
    args.push(destination.clone());
    RsyncSpec {
        source,
        destination,
        args,
    }
}

fn with_trailing_slash(path: &Path) -> PathBuf {
    let os = path.as_os_str();
    if os.to_string_lossy().ends_with('/') {
        return path.to_path_buf();
    }
    let mut owned = os.to_os_string();
    owned.push("/");
    PathBuf::from(owned)
}

/// `mkdir -p` the remote directory. A spawn failure or non-zero status is
/// returned before rsync runs. Stderr from ssh is included in that error.
fn ensure_remote_dir(user: &str, host: &str, remote_dir: &str) -> Result<()> {
    let dir = quote_remote_path(remote_dir);
    let mut child = Command::new("ssh")
        .arg(format!("{user}@{host}"))
        .arg(format!("mkdir -p {dir}"))
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning ssh")?;
    let mut stderr_bytes = Vec::new();
    let read_result = match child.stderr.take() {
        Some(mut stderr) => stderr.read_to_end(&mut stderr_bytes),
        None => Ok(0),
    };
    let status = child.wait().context("waiting for ssh")?;
    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr_bytes);
        let detail = detail.trim();
        if detail.is_empty() {
            bail!("remote mkdir failed with {status}");
        }
        bail!("remote mkdir failed with {status}: {detail}");
    }
    read_result.context("reading ssh stderr")?;
    Ok(())
}

/// Copy rsync's stdout to this process's stdout, in order, and count non-empty
/// lines. A line is empty when it has no bytes before its newline.
fn count_itemized_lines(pipe: impl Read) -> Result<usize> {
    let mut reader = BufReader::new(pipe);
    let mut out = std::io::stdout();
    let mut count = 0usize;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .context("reading rsync stdout")?;
        if n == 0 {
            break;
        }
        out.write_all(&line).context("writing rsync stdout")?;
        let _ = out.flush();
        let mut end = line.len();
        if line.last() == Some(&b'\n') {
            end -= 1;
            if end > 0 && line[end - 1] == b'\r' {
                end -= 1;
            }
        }
        if end > 0 {
            count += 1;
        }
    }
    Ok(count)
}

/// Create `remote_dir` on the host, then rsync the contents of `local_dir`
/// into it. Returns how many non-empty itemized lines rsync wrote.
///
/// Does not run a remote script and does not print the summary line. A
/// non-zero mkdir or rsync status fails the deploy. Empty rsync stdout is `0`.
pub fn sync_dir(
    user: &str,
    host: &str,
    local_dir: &Path,
    remote_dir: &str,
    delete: bool,
    exclude: Option<&str>,
) -> Result<usize> {
    ensure_remote_dir(user, host, remote_dir)?;
    let spec = rsync_spec(user, host, local_dir, remote_dir, delete, exclude);
    // COPYFILE_DISABLE=1 is set on the process, not passed as an rsync
    // argument, so macOS does not add AppleDouble `._*` files to the transfer.
    let mut child = Command::new("rsync")
        .args(&spec.args)
        .env("COPYFILE_DISABLE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("spawning rsync")?;
    let stdout = child.stdout.take().context("rsync stdout was not piped")?;
    let forwarded = count_itemized_lines(stdout);
    let status = child.wait().context("waiting for rsync")?;
    if !status.success() {
        bail!("rsync failed with {status}");
    }
    forwarded
}

/// Pipe `script` into `ssh user@host` running in `remote_dir`, writing its
/// stdout to `log`. Returns the remote exit code.
pub fn run_script(
    user: &str,
    host: &str,
    remote_dir: &str,
    script: &[u8],
    log: File,
) -> Result<i32> {
    let mut child = Command::new("ssh")
        .arg(format!("{user}@{host}"))
        .arg(format!("cd {} && bash -s", quote_remote_path(remote_dir)))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .spawn()
        .context("spawning ssh")?;
    // Dropping the handle after the write closes stdin, sending EOF.
    child.stdin.take().unwrap().write_all(script)?;
    Ok(child.wait()?.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::quote_remote_path as q;
    use super::{log_exclude, rsync_spec};
    use std::path::{Path, PathBuf};

    #[test]
    fn quoting() {
        assert_eq!(q("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(q("it's"), r"'it'\''s'");
        assert_eq!(q("~/x y"), "~/'x y'");
        assert_eq!(q("~"), "~");
        assert_eq!(q("~/"), "~/");
    }

    #[test]
    fn rsync_spec_source_destination_and_argv_order() {
        let remote = "~/x y";
        let spec = rsync_spec(
            "ada",
            "lab.cs.utexas.edu",
            Path::new("/work/app"),
            remote,
            false,
            None,
        );
        let destination = format!("ada@lab.cs.utexas.edu:{}", q(remote));
        assert_eq!(destination, "ada@lab.cs.utexas.edu:~/'x y'");
        assert_eq!(spec.destination, destination);
        assert!(spec.source.to_string_lossy().ends_with('/'));
        assert_eq!(spec.source.to_string_lossy(), "/work/app/");
        assert_eq!(
            spec.args,
            vec![
                "-a".to_string(),
                "-z".to_string(),
                "-i".to_string(),
                "--partial".to_string(),
                "-e".to_string(),
                "ssh".to_string(),
                "/work/app/".to_string(),
                destination,
            ]
        );
    }

    #[test]
    fn rsync_spec_does_not_double_an_existing_trailing_slash() {
        let spec = rsync_spec("u", "h", Path::new("/tmp/proj/"), "/r", false, None);
        assert_eq!(spec.source.to_string_lossy(), "/tmp/proj/");
        assert_eq!(spec.args[spec.args.len() - 2], "/tmp/proj/");
    }

    #[test]
    fn rsync_spec_delete_and_exclude_only_when_requested() {
        let plain = rsync_spec("u", "h", Path::new("/tmp/proj"), "/r", false, None);
        assert!(!plain.args.iter().any(|arg| arg == "--delete"));
        assert!(!plain.args.iter().any(|arg| arg.starts_with("--exclude")));

        let deleted = rsync_spec("u", "h", Path::new("/tmp/proj"), "/r", true, None);
        let destination = format!("u@h:{}", q("/r"));
        assert_eq!(
            deleted.args,
            vec![
                "-a".to_string(),
                "-z".to_string(),
                "-i".to_string(),
                "--partial".to_string(),
                "--delete".to_string(),
                "-e".to_string(),
                "ssh".to_string(),
                "/tmp/proj/".to_string(),
                destination,
            ]
        );

        let excluded = rsync_spec("u", "h", Path::new("/tmp/proj"), "/r", false, Some("logs"));
        assert_eq!(excluded.args[4], "--exclude=logs");
        assert!(!excluded.args.iter().any(|arg| arg == "--delete"));

        let both = rsync_spec(
            "u",
            "h",
            Path::new("/tmp/proj"),
            "/r",
            true,
            Some("logs/nested"),
        );
        assert_eq!(both.args[4], "--delete");
        assert_eq!(both.args[5], "--exclude=logs/nested");
        assert_eq!(both.args[6], "-e");
        assert_eq!(both.args[7], "ssh");
    }

    #[test]
    fn rsync_spec_flags_are_the_portable_set() {
        let spec = rsync_spec("u", "h", Path::new("/tmp/proj"), "/r", true, Some("logs"));
        for flag in ["-a", "-z", "-i", "--partial"] {
            assert!(spec.args.iter().any(|arg| arg == flag), "{flag} missing");
        }
        let e = spec
            .args
            .iter()
            .position(|arg| arg == "-e")
            .expect("-e ssh");
        assert_eq!(spec.args[e + 1], "ssh");
        for banned in [
            "--info",
            "--no-xattrs",
            "--protect-args",
            "COPYFILE_DISABLE",
        ] {
            assert!(
                !spec
                    .args
                    .iter()
                    .any(|arg| arg == banned || arg.starts_with(&format!("{banned}="))),
                "{banned} should not be an rsync arg"
            );
        }
    }

    struct TempTree(PathBuf);

    impl TempTree {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "utcs-deploy-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempTree(path)
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn log_exclude_relative_inside_local_dir() {
        let tree = TempTree::new("exclude");
        let root = &tree.0;
        let local = root.join("proj");
        let logs = local.join("logs");
        let nested = logs.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let sibling = root.join("proj-extra");
        std::fs::create_dir_all(&sibling).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        assert_eq!(log_exclude(&local, &logs).as_deref(), Some("logs"));
        assert_eq!(log_exclude(&local, &nested).as_deref(), Some("logs/nested"));
        let nested_rel = log_exclude(&local, &nested).unwrap();
        assert!(!nested_rel.is_empty());
        assert_ne!(nested_rel, ".");
        assert!(!nested_rel.contains('\\'));
        assert!(!nested_rel.starts_with('/'));

        assert_eq!(log_exclude(&local, &local), None);
        assert_eq!(log_exclude(&local, &local.join("logs").join("..")), None);
        assert_eq!(
            log_exclude(&local, &nested.join("..")).as_deref(),
            Some("logs")
        );
        assert_eq!(log_exclude(&local, &sibling), None);
        assert_eq!(log_exclude(&local, &outside), None);
        assert_eq!(log_exclude(&nested, &local), None);
        assert_eq!(log_exclude(&local, &local.join("missing")), None);
        assert_eq!(log_exclude(&root.join("missing-local"), &logs), None);

        let link = local.join("loglink");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        assert_eq!(log_exclude(&local, &link).as_deref(), Some("logs/nested"));
        let out_link = local.join("outlink");
        std::os::unix::fs::symlink(&outside, &out_link).unwrap();
        assert_eq!(log_exclude(&local, &out_link), None);
    }
}
