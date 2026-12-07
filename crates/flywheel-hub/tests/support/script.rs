use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub fn write_script(path: &Path, contents: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write a script");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(contents.as_bytes())
        .expect("write the script");
    let status = child.wait().expect("wait for /bin/sh");
    assert!(status.success(), "writing {}: {status}", path.display());
}
