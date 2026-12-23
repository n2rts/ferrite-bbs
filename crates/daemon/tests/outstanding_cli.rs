//! `ferrite-bbs outstanding-jnos`: exit 0 only with complete coverage, 2
//! without; `--save` makes a new file and never replaces one; `--compare`
//! shows what a drain changed. Synthetic, fake calls.

use std::path::Path;
use std::process::{Command, Output};

fn report(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ferrite-bbs"))
        .current_dir(dir)
        .args(["--config", "none.toml", "outstanding-jnos", "jnos", "--no-routes"])
        .args(args)
        .output()
        .unwrap()
}

fn write(dir: &Path, name: &str, text: &str) {
    let p = dir.join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

#[test]
fn coverage_sets_the_exit_code_and_runs_compare() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "jnos/spool/forward.bbs", "---\r\nq2xyz\r\ntech\r\n---\r\n");
    write(
        d.path(),
        "jnos/spool/mail/tech.txt",
        "From q3def Sat Dec 19 14:51:19 2026\r\nMessage-Id: <1_Q3DEF@q3def.bbs>\r\nTo: tech@ww\r\n\
         X-BBS-Msg-Type: B\r\n\r\nbody\r\n\r\n",
    );

    // No queue directory: incomplete.
    let out = report(d.path(), &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("INCOMPLETE") && text.contains("no mqueue directory"), "{text}");

    // An empty one: complete, one bulletin owed; saved.
    std::fs::create_dir_all(d.path().join("jnos/spool/mqueue")).unwrap();
    let out = report(d.path(), &["--save", "before.json"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("1 outstanding") && text.contains("1_Q3DEF"), "{text}");
    assert!(d.path().join("before.json").exists());

    // Never over an existing file.
    let again = report(d.path(), &["--save", "before.json"]);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("already exists"));

    // JNOS sent it (marked it) and queued a job meanwhile.
    write(
        d.path(),
        "jnos/spool/mail/tech.txt",
        "From q3def Sat Dec 19 14:51:19 2026\r\nMessage-Id: <1_Q3DEF@q3def.bbs>\r\nTo: tech@ww\r\n\
         X-BBS-Msg-Type: B\r\nX-Forwarded-To: Q2XYZ\r\n\r\nbody\r\n\r\n",
    );
    write(
        d.path(),
        "jnos/spool/mqueue/7.wrk",
        "example.org\nq5jkl@q1abc.example.org\nlate@example.org\n",
    );
    write(d.path(), "jnos/spool/mqueue/7.txt", "To: late@example.org\n\nlate\n");
    let out = report(d.path(), &["--compare", "before.json"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("1 added, 1 gone"), "{text}");
    assert!(text.contains("added   SMTP job 7 to late@example.org"), "{text}");
    assert!(text.contains("gone    Q2XYZ outstanding (1_Q3DEF)"), "{text}");
}
