//! Integration tests: run the `clanky-subagents` binary against a stub
//! `clanky` placed first on PATH. The stub echoes its argv in a stable
//! format and varies behavior by keywords in the instruction.

use std::io::Write;
use std::process::{Command, Output};

const STUB: &str = r#"#!/bin/sh
# Echo argv as lines, then act on keywords in the instruction
# (the last argument).
printf 'ARG %s\n' "$@" | head -c 4000
instr=$(eval "printf '%s' \"\${$#}\"")
case "$instr" in
  *sleep*) sleep 4 ;;
  *fail*) exit 3 ;;
  # A job killed from outside (the user's `kill`, the OOM killer): the
  # child dies by signal, so there is no exit code to report.
  *selfterm*) kill -TERM $$ ;;
  *selfkill9*) kill -KILL $$ ;;
  *stderr*) echo "stub stderr" >&2 ;;
  *big*) head -c 2097152 /dev/zero | tr '\0' 'x' ;;
  # A grandchild that daemonizes out of the job's process group (setsid)
  # and holds the stdout pipe: no process-group kill can reach it, so only
  # a *bounded* capture join keeps the job from running to its 60s.
  *pipeholder*) setsid sh -c 'sleep 60' & echo "started"; wait ;;
  # A helper left behind in the job's own group that holds the pipes: the
  # job is finished, but the pipes are not closed, so an unbounded capture
  # join would hang the batch on a job that already exited.
  *leavehelper*) sleep 60 & echo "left a helper"; exit 0 ;;
  # A job that cleans up on TERM the way clanky does: it runs a helper in
  # its own session/process group (like the bash tool) that would write a
  # marker after a delay, and only its TERM trap kills that group. The
  # runner must give the job a grace after TERM before SIGKILLing it —
  # killing at once leaves the helper running.
  *cleanup*)
    marker=${instr#cleanup }
    setsid sh -c "sleep 2; echo hit > '$marker'" &
    helper=$!
    trap 'sleep 0.2; kill -TERM -$helper; kill -KILL -$helper; exit 143' TERM
    echo started
    while :; do sleep 1; done
    ;;
esac
"#;

static DIR_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A fresh stub dir per call: tests run in parallel within this binary and
/// rewriting a stub file another test is currently executing fails (ETXTBSY).
fn setup() -> std::path::PathBuf {
    let n = DIR_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("clanky-subagents-test-{}-{n}", std::process::id()));
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("clanky"), STUB).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(bin.join("clanky"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    bin
}

fn run(bin: &std::path::Path, input: &str) -> Output {
    let exe = env!("CARGO_BIN_EXE_clanky-subagents");
    Command::new(exe)
        .arg(input)
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .output()
        .expect("run clanky-subagents")
}

fn jobs_of(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).expect("valid result JSON")
}

#[test]
fn runs_jobs_in_parallel_and_reports_in_input_order() {
    let bin = setup();
    let input = r#"{"jobs":[
        {"id":"a","instruction":"plain search"},
        {"id":"b","instruction":"plain tests"},
        {"id":"c","instruction":"fail here"}
    ]}"#;
    let out = run(&bin, input);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let ids: Vec<&str> = v["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["a", "b", "c"]);
    for j in v["jobs"].as_array().unwrap() {
        assert!(j["stdout"].as_str().unwrap().contains("ARG -pq"));
    }
    assert_eq!(v["jobs"][2]["exit"], serde_json::json!(3));
}

#[test]
fn passes_options_and_defaults_to_argv() {
    let bin = setup();
    let input = r#"{"defaults":{"model":"default-model","thinking":"off"},
      "jobs":[
        {"id":"a","instruction":"job a","model":"own-model"},
        {"id":"b","instruction":"job b"}
    ]}"#;
    let out = run(&bin, input);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let a = v["jobs"][0]["stdout"].as_str().unwrap();
    assert!(a.contains("ARG --model"), "{a}");
    assert!(a.contains("own-model"), "{a}");
    assert!(a.contains("ARG --thinking"), "{a}");
    assert!(a.contains("off"), "{a}");
    let b = v["jobs"][1]["stdout"].as_str().unwrap();
    assert!(b.contains("default-model"), "{b}");
    assert!(b.contains("job b"), "{b}");
}

#[test]
fn no_session_opt_out_reaches_argv() {
    let bin = setup();
    let input = r#"{"defaults":{"no_session":true},
      "jobs":[
        {"id":"a","instruction":"job a","no_session":false},
        {"id":"b","instruction":"job b"}
    ]}"#;
    let out = run(&bin, input);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let a = v["jobs"][0]["stdout"].as_str().unwrap();
    assert!(!a.contains("--no-session"), "job opt-out false wins: {a}");
    let b = v["jobs"][1]["stdout"].as_str().unwrap();
    assert!(b.contains("--no-session"), "default applies: {b}");
}

#[test]
fn parallel_jobs_overlap_in_time() {
    let bin = setup();
    // Two 4-second jobs at the default max_parallel (= job count) must
    // finish in ~4s, not ~8s, if they actually overlapped.
    let input = r#"{"jobs":[
        {"id":"a","instruction":"slow sleep job a"},
        {"id":"b","instruction":"slow sleep job b"}
    ]}"#;
    let start = std::time::Instant::now();
    let out = run(&bin, input);
    assert!(out.status.success());
    assert!(
        start.elapsed().as_secs() < 7,
        "jobs did not overlap: {:?}",
        start.elapsed()
    );
}

#[test]
fn timeout_kills_job_and_reports_partial_output() {
    let bin = setup();
    let input = r#"{"timeout_secs":1,"jobs":[
        {"id":"a","instruction":"sleep a lot"}
    ]}"#;
    let start = std::time::Instant::now();
    let out = run(&bin, input);
    assert!(start.elapsed().as_secs() < 20);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let j = &v["jobs"][0];
    assert_eq!(j["error"].as_str().unwrap(), "timeout after 1s");
    // The stub echoes its argv before sleeping, so partial stdout exists.
    assert!(j["stdout"].as_str().unwrap().contains("ARG -pq"));
}

#[test]
fn duplicate_ids_fail_with_nonzero_exit() {
    let bin = setup();
    let out = run(
        &bin,
        r#"{"jobs":[{"id":"a","instruction":"x"},{"id":"a","instruction":"y"}]}"#,
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("duplicate job id `a`"));
}

#[test]
fn empty_jobs_fail() {
    let bin = setup();
    let out = run(&bin, r#"{"jobs":[]}"#);
    assert!(!out.status.success());
}

#[test]
fn unknown_field_named_in_error() {
    let bin = setup();
    let out = run(&bin, r#"{"jobs":[{"id":"a","instruction":"x","bogus":1}]}"#);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("bogus"), "{stderr}");
}

#[test]
fn denied_options_cannot_appear_in_argv() {
    let bin = setup();
    // A job id or instruction crafted to look like a flag is still just
    // the instruction value; argv only ever contains the allow-list.
    let input = r#"{"jobs":[{"id":"a","instruction":"--resume"}]}"#;
    let out = run(&bin, input);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let stdout = v["jobs"][0]["stdout"].as_str().unwrap();
    // The instruction is passed as a single argv entry: "--resume" appears
    // once, after -pq, never as a parsed flag (the stub shows one ARG line).
    assert_eq!(stdout.matches("--resume").count(), 1);
}

#[test]
fn reads_input_from_stdin() {
    let bin = setup();
    let exe = env!("CARGO_BIN_EXE_clanky-subagents");
    let mut child = Command::new(exe)
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"jobs":[{"id":"a","instruction":"from stdin"}]}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("from stdin"));
}

#[test]
fn oversized_stream_keeps_tail_with_marker() {
    let bin = setup();
    let input = r#"{"jobs":[{"id":"a","instruction":"big output"}]}"#;
    let out = run(&bin, input);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let stdout = v["jobs"][0]["stdout"].as_str().unwrap();
    assert!(
        stdout.starts_with("[output truncated, kept last 1 MiB]"),
        "{stdout:.100}"
    );
    // Roughly the tail: no more than cap + marker + lossy slack.
    assert!(
        stdout.len() < MAX_STREAM_BYTES + 1_000_000 / 10,
        "{}",
        stdout.len()
    );
}

const MAX_STREAM_BYTES: usize = 1024 * 1024;

#[test]
fn missing_clanky_reports_spawn_error_per_job() {
    let dir = std::env::temp_dir().join(format!("clanky-subagents-empty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_clanky-subagents"))
        .arg(r#"{"jobs":[{"id":"a","instruction":"x"}]}"#)
        .env("PATH", dir.display().to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "batch still exits 0");
    let v = jobs_of(&out);
    assert!(
        v["jobs"][0]["error"]
            .as_str()
            .unwrap()
            .starts_with("spawn:")
    );
}

#[test]
fn a_dash_leading_instruction_is_not_parsed_as_a_flag() {
    // Finding 27: the instruction is a trailing positional, so an
    // instruction that begins with `-` would be flag-parsed by clap
    // (`--resume`, say). The runner pushes `--` before it, so the value
    // reaches argv verbatim and the job still runs.
    let bin = setup();
    let out = run(&bin, r#"{"jobs":[{"id":"a","instruction":"--resume"}]}"#);
    assert!(out.status.success());
    let v = jobs_of(&out);
    let j = &v["jobs"][0];
    let stdout = j["stdout"].as_str().unwrap();
    assert_eq!(j["exit"], serde_json::json!(0), "{stdout}");
    // The argv the stub saw: `-pq`, then the `--` separator, then the
    // instruction as one argument.
    assert!(
        stdout.contains("ARG -pq\nARG --\nARG --resume\n"),
        "{stdout}"
    );
}

#[test]
fn timeout_is_not_extended_by_a_pipe_holding_grandchild() {
    // Finding 28: if the process-group kill does not reach a pipe-holding
    // grandchild, the capture-thread joins would block past `timeout_secs`
    // forever. The joins are bounded on the timeout path, so the job
    // returns within the timeout plus a short grace.
    let bin = setup();
    let input = r#"{"timeout_secs":1,"jobs":[
        {"id":"a","instruction":"pipeholder job"}
    ]}"#;
    let start = std::time::Instant::now();
    let out = run(&bin, input);
    let elapsed = start.elapsed();
    assert!(out.status.success());
    let v = jobs_of(&out);
    let j = &v["jobs"][0];
    assert_eq!(j["error"].as_str().unwrap(), "timeout after 1s");
    // 1s timeout + JOIN_GRACE (5s) + slack. The unbounded-join bug took the
    // grandchild's full 60s, so this bound is what catches a regression.
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "job ran past its timeout: {elapsed:?}"
    );
}

#[test]
fn a_timed_out_job_gets_a_grace_to_clean_up_its_own_child_group() {
    // Finding: the bash tool gives every command its own process group, so
    // the job group's TERM never reaches it. clanky's TERM handler stops the
    // turn and kills that group; the runner must let the job run that
    // handler before SIGKILLing it, or the tool group survives the timeout.
    // The stub models the same shape: its helper runs in its own
    // session/group and only the stub's TERM trap kills it.
    let bin = setup();
    let marker = bin.join("cleanup-marker");
    let input = format!(
        r#"{{"timeout_secs":1,"jobs":[{{"id":"a","instruction":"cleanup {}"}}]}}"#,
        marker.display()
    );
    let out = run(&bin, &input);
    assert!(out.status.success());
    let v = jobs_of(&out);
    assert_eq!(v["jobs"][0]["error"].as_str().unwrap(), "timeout after 1s");
    // Wait past when the helper would have written the marker.
    std::thread::sleep(std::time::Duration::from_millis(2500));
    assert!(
        !marker.exists(),
        "the job's own child group outlived the timeout: {}",
        marker.display()
    );
}

#[test]
fn signal_killed_job_reports_a_nonzero_exit_and_the_signal() {
    // The reported bug: a job killed from outside (`kill`, the OOM killer,
    // a crashed plugin) dies *by signal*, so `ExitStatus::code()` is None.
    // It used to be reported as no `exit` field at all, which reads as "the
    // job is still running" and, worse, `exit != 0` checks silently passed.
    // It must instead read as a failure, with the reason named.
    let bin = setup();
    let out = run(
        &bin,
        r#"{"jobs":[
            {"id":"term","instruction":"selfterm now"},
            {"id":"kill9","instruction":"selfkill9 now"},
            {"id":"ok","instruction":"plain job"}
        ]}"#,
    );
    assert!(out.status.success(), "the batch still ran");
    let v = jobs_of(&out);
    // 128+N is the shell convention, so any `exit != 0` test sees a failure.
    assert_eq!(v["jobs"][0]["exit"], serde_json::json!(143), "{}", v);
    assert_eq!(v["jobs"][1]["exit"], serde_json::json!(137), "{}", v);
    // The reason is spelled out, not left to be decoded from the number.
    assert_eq!(
        v["jobs"][0]["stderr"].as_str().unwrap(),
        "killed by signal 15 (Term)"
    );
    assert_eq!(
        v["jobs"][1]["stderr"].as_str().unwrap(),
        "killed by signal 9 (Kill)"
    );
    // Partial output survives, and the ordinary jobs are untouched.
    assert!(
        v["jobs"][0]["stdout"].as_str().unwrap().contains("ARG -pq"),
        "{}",
        v["jobs"][0]
    );
    assert_eq!(v["jobs"][2]["exit"], serde_json::json!(0));
    assert_eq!(v["jobs"][2]["stderr"].as_str().unwrap(), "");
}

#[test]
fn normal_exit_codes_are_unaffected_by_signal_handling() {
    // The counterpart guard: keeping the reaped status (rather than asking
    // a second time) must not disturb the ordinary paths.
    let bin = setup();
    let out = run(
        &bin,
        r#"{"jobs":[
            {"id":"ok","instruction":"plain"},
            {"id":"bad","instruction":"fail here"}
        ]}"#,
    );
    let v = jobs_of(&out);
    assert_eq!(v["jobs"][0]["exit"], serde_json::json!(0));
    assert_eq!(v["jobs"][1]["exit"], serde_json::json!(3));
    for j in v["jobs"].as_array().unwrap() {
        assert!(
            j.get("error").is_none(),
            "no error field on a clean exit: {j}"
        );
    }
}

#[test]
fn a_helper_holding_the_pipes_does_not_hang_a_finished_job() {
    // The companion to the timeout case: the job *exits* (here cleanly, and
    // in the reported bug by signal) while a child it spawned still holds
    // the capture pipes. The join used to be unbounded off the timeout path,
    // so the whole batch hung on a job that had already finished. The
    // readers now wait out a grace and the group is signalled, so the batch
    // returns — with the output, since the helper is in the job's group.
    let bin = setup();
    let input = r#"{"jobs":[
        {"id":"a","instruction":"leavehelper now"},
        {"id":"b","instruction":"plain job"}
    ]}"#;
    let start = std::time::Instant::now();
    let out = run(&bin, input);
    let elapsed = start.elapsed();
    assert!(out.status.success());
    // 5s grace + 0.5s TERM flush + slack; the hang was unbounded (60s here).
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "the batch hung on a finished job: {elapsed:?}"
    );
    let v = jobs_of(&out);
    assert_eq!(v["jobs"][0]["exit"], serde_json::json!(0));
    // The helper was in the job's group, so the grace-expiry TERM closes the
    // pipes and the bytes are kept, not discarded.
    let stdout = v["jobs"][0]["stdout"].as_str().unwrap();
    assert!(stdout.contains("left a helper"), "{stdout}");
    assert_eq!(v["jobs"][0]["stderr"].as_str().unwrap(), "");
    assert_eq!(v["jobs"][1]["exit"], serde_json::json!(0));
}
