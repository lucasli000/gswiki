//! M4 OS-isolated Python sandbox (Seatbelt + rlimit + process-group timeout + AST audit).
//! Public signatures FIXED by lead for parallel implementation. Replace stub bodies preserving signatures.
//!
//! [修改内容→影响范围→验证方式]
//! AST 白名单审计 + macOS Seatbelt 白名单沙箱（`deny default` + 显式 `deny network*`）+ runner rlimit + 进程组墙钟超时与 RSS 兜底。
//! 仅影响 `sandbox` 模块，不接触 Store 或 DB 连接；测试全部使用 `tempfile::tempdir()` 真实沙箱验证。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const AUDITOR_PY: &str = include_str!("../assets/skill_auditor.py");
const RUNNER_PY: &str = include_str!("../assets/skill_runner.py");
const AUDIT_TIMEOUT_MS: u64 = 3000;
const BACKEND_AST: &str = "ast-audit";
const BACKEND_SEATBELT: &str = "seatbelt+ast+rlimit";

// 受信引导脚本只在沙箱外执行一次，用于取得真实解释器二进制（绕过 /usr/bin/python3 xcode-select 壳）、
// Python.app 内部 posix_spawn 目标与 sys.prefix 安装前缀；候选代码永远不参与该步骤。
const BOOTSTRAP_PY: &str = r#"import sys, os, json
exe_real = os.path.realpath(sys.executable)
pref = sys.prefix
pref_real = os.path.realpath(sys.prefix)
bpref = getattr(sys, "base_prefix", sys.prefix)
bpref_real = os.path.realpath(bpref)
app_lit = os.path.join(pref, "Resources/Python.app/Contents/MacOS/Python")
app_real = os.path.join(pref_real, "Resources/Python.app/Contents/MacOS/Python")
execs = []
for p in [sys.executable, exe_real, app_lit, app_real]:
    if p and p not in execs:
        execs.append(p)
prefixes = []
for p in [pref, pref_real, bpref, bpref_real]:
    if p and p != "/" and p not in prefixes:
        prefixes.append(p)
print(json.dumps({"canonical_bin": exe_real, "execs": execs, "prefixes": prefixes}))
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxLimits {
    pub timeout_ms: u64,
    pub cpu_secs: u64,
    pub memory_mb: u64,
    pub max_output_bytes: usize,
}
impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            timeout_ms: 1500,
            cpu_secs: 2,
            memory_mb: 256,
            max_output_bytes: 262_144,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxResult {
    pub ok: bool,
    pub output: Value,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub sandbox_backend: String,
}

pub fn audit_python_source(source: &str) -> std::result::Result<(), String> {
    if source.len() > 512 * 1024 {
        return Err("python source exceeds 512 KiB audit limit".to_string());
    }
    let dir =
        ScratchDir::create("audit").map_err(|e| format!("create audit tempdir failed: {e}"))?;
    let src_path = dir.path().join("candidate.py");
    let auditor_path = dir.path().join("skill_auditor.py");
    fs::write(&src_path, source.as_bytes()).map_err(|e| format!("write source failed: {e}"))?;
    fs::write(&auditor_path, AUDITOR_PY.as_bytes())
        .map_err(|e| format!("write auditor failed: {e}"))?;

    let python_bin = Path::new("/usr/bin/python3");
    let args: Vec<OsString> = vec![
        OsString::from("-I"),
        OsString::from("-S"),
        auditor_path.as_os_str().to_owned(),
        src_path.as_os_str().to_owned(),
    ];
    let out = run_bounded(
        python_bin,
        &args,
        &[("PATH", "/usr/bin:/bin")],
        AUDIT_TIMEOUT_MS,
        dir.path(),
    )?;
    let last_line = out
        .stdout
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "auditor produced no JSON output (status {}): {}",
                out.status,
                truncate(&out.stderr, 400)
            )
        })?;
    let parsed: Value = serde_json::from_str(last_line)
        .map_err(|e| format!("auditor JSON parse failed: {e}; raw={last_line}"))?;
    let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if ok && out.status.success() {
        return Ok(());
    }
    let reason = parsed
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("audit rejected (status {})", out.status));
    Err(reason)
}

pub fn run_python_sandbox(source: &str, params: &Value, limits: &SandboxLimits) -> SandboxResult {
    let started = Instant::now();
    if let Err(err) = audit_python_source(source) {
        return SandboxResult {
            ok: false,
            output: Value::Null,
            error: Some(err),
            duration_ms: elapsed_ms(started),
            sandbox_backend: BACKEND_AST.to_string(),
        };
    }

    let runtime = match python_runtime() {
        Ok(rt) => rt,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!("python runtime resolution failed: {err}")),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };

    let dir = match ScratchDir::create("sandbox") {
        Ok(d) => d,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!("create sandbox tempdir failed: {err}")),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };
    // macOS /tmp 是软链，Seatbelt 子路径匹配必须全部使用 canonical 路径（/private/tmp/...）。
    let scratch = match fs::canonicalize(dir.path()) {
        Ok(p) => p,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!("canonicalize scratch failed: {err}")),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };

    let candidate_path = scratch.join("candidate.py");
    let runner_path = scratch.join("runner.py");
    let input_path = scratch.join("input.json");
    let output_path = scratch.join("output.json");

    let input_doc = json!({
        "params": params,
        "limits": {
            "timeout_ms": limits.timeout_ms,
            "cpu_secs": limits.cpu_secs,
            "memory_mb": limits.memory_mb,
            "max_output_bytes": limits.max_output_bytes,
        }
    });
    let write_res = (|| -> std::io::Result<()> {
        fs::write(&candidate_path, source.as_bytes())?;
        fs::write(&runner_path, RUNNER_PY.as_bytes())?;
        fs::write(&input_path, serde_json::to_vec(&input_doc)?)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        return SandboxResult {
            ok: false,
            output: Value::Null,
            error: Some(format!("prepare sandbox files failed: {err}")),
            duration_ms: elapsed_ms(started),
            sandbox_backend: BACKEND_SEATBELT.to_string(),
        };
    }

    let profile = build_seatbelt_profile(runtime, &scratch);
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p")
        .arg(&profile)
        .arg(&runtime.canonical_bin)
        .arg("-I")
        .arg("-S")
        .arg(&runner_path)
        .arg(&candidate_path)
        .arg(&input_path)
        .arg(&output_path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &scratch)
        .env("TMPDIR", &scratch)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!("spawn sandbox-exec failed: {err}")),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };
    let pgid = child.id();

    // RSS 兜底：macOS 内核拒绝 setrlimit(RLIMIT_AS)（EINVAL），runner 内 trace 检查之外，
    // Rust 侧每轮轮询额外检查进程 RSS，拦截纯 C 层单次大分配（如列表乘法）造成的内存膨胀。
    let mem_budget_bytes = limits
        .memory_mb
        .saturating_mul(1024 * 1024)
        .max(32 * 1024 * 1024);

    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(err) => {
                kill_and_reap(&mut child);
                break Err(format!("sandbox try_wait failed: {err}"));
            }
        }
        if elapsed_ms(started) > limits.timeout_ms {
            kill_and_reap(&mut child);
            break Err(format!(
                "sandbox wall-clock timeout exceeded {} ms",
                limits.timeout_ms
            ));
        }
        if let Some(rss) = child_rss_bytes(pgid) {
            if rss > mem_budget_bytes {
                kill_and_reap(&mut child);
                break Err(format!(
                    "sandbox memory limit exceeded (rss {} bytes > budget {} bytes)",
                    rss, mem_budget_bytes
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let status = match exit_status {
        Ok(s) => s,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(err),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };

    let meta = match fs::metadata(&output_path) {
        Ok(m) => m,
        Err(_) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!(
                    "sandbox exited without valid output.json (status {status})"
                )),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };
    if meta.len() > limits.max_output_bytes as u64 {
        return SandboxResult {
            ok: false,
            output: Value::Null,
            error: Some(format!(
                "output.json size {} exceeds max_output_bytes {}",
                meta.len(),
                limits.max_output_bytes
            )),
            duration_ms: elapsed_ms(started),
            sandbox_backend: BACKEND_SEATBELT.to_string(),
        };
    }

    let bytes = match fs::read(&output_path) {
        Ok(b) => b,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!("read output.json failed: {err}")),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(err) => {
            return SandboxResult {
                ok: false,
                output: Value::Null,
                error: Some(format!("output.json is not valid JSON: {err}")),
                duration_ms: elapsed_ms(started),
                sandbox_backend: BACKEND_SEATBELT.to_string(),
            };
        }
    };

    let runner_ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let duration_ms = parsed
        .get("duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| elapsed_ms(started));
    if status.success() && runner_ok {
        return SandboxResult {
            ok: true,
            output: parsed.get("output").cloned().unwrap_or(Value::Null),
            error: None,
            duration_ms,
            sandbox_backend: BACKEND_SEATBELT.to_string(),
        };
    }
    let error = parsed
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("sandbox execution failed (status {status})"));
    SandboxResult {
        ok: false,
        output: Value::Null,
        error: Some(error),
        duration_ms,
        sandbox_backend: BACKEND_SEATBELT.to_string(),
    }
}

/// 纯 std 临时目录（`tempfile` 仅是 dev-dependency，库代码不可依赖它）。
/// 创建权限 0700，Drop 时自动 `remove_dir_all`，保证正常返回或提前 Err 都不留残留目录。
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn create(tag: &str) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir();
        for _ in 0..32 {
            let name = format!("gswiki-{tag}-{}", uuid::Uuid::new_v4().simple());
            let candidate = base.join(name);
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700));
                    return Ok(Self { path: candidate });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique scratch directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

struct PythonRuntime {
    canonical_bin: PathBuf,
    exec_literals: Vec<String>,
    read_prefixes: Vec<String>,
    meta_literals: Vec<String>,
}

fn python_runtime() -> std::result::Result<&'static PythonRuntime, String> {
    static RUNTIME: OnceLock<std::result::Result<PythonRuntime, String>> = OnceLock::new();
    match RUNTIME.get_or_init(resolve_python_runtime) {
        Ok(rt) => Ok(rt),
        Err(err) => Err(err.clone()),
    }
}

fn resolve_python_runtime() -> std::result::Result<PythonRuntime, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let p = dir.join("python3");
            if p.is_file() && !candidates.contains(&p) {
                candidates.push(p);
            }
        }
    }
    let fallback = PathBuf::from("/usr/bin/python3");
    if !candidates.contains(&fallback) {
        candidates.push(fallback);
    }

    let mut last_err = "no python3 candidate found".to_string();
    for candidate in candidates {
        let tmp = ScratchDir::create("bootstrap")
            .map_err(|e| format!("bootstrap tempdir failed: {e}"))?;
        let args: Vec<OsString> = vec![
            OsString::from("-I"),
            OsString::from("-S"),
            OsString::from("-c"),
            OsString::from(BOOTSTRAP_PY),
        ];
        let out = match run_bounded(
            &candidate,
            &args,
            &[("PATH", "/usr/bin:/bin")],
            AUDIT_TIMEOUT_MS,
            tmp.path(),
        ) {
            Ok(o) => o,
            Err(e) => {
                last_err = format!("bootstrap {candidate:?} failed: {e}");
                continue;
            }
        };
        if !out.status.success() {
            last_err = format!("bootstrap {candidate:?} non-zero: {}", out.stderr);
            continue;
        }
        let info: Value = match serde_json::from_str(out.stdout.trim()) {
            Ok(v) => v,
            Err(e) => {
                last_err = format!("bootstrap JSON parse failed: {e}");
                continue;
            }
        };
        let Some(canonical_bin_str) = info.get("canonical_bin").and_then(Value::as_str) else {
            last_err = "bootstrap missing canonical_bin".to_string();
            continue;
        };
        let canonical_bin = canonical_or_self(Path::new(canonical_bin_str));

        let mut exec_set = BTreeSet::new();
        exec_set.insert(canonical_bin.to_string_lossy().into_owned());
        if let Some(arr) = info.get("execs").and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                let p = Path::new(item);
                if p.is_file() {
                    exec_set.insert(item.to_string());
                    exec_set.insert(canonical_or_self(p).to_string_lossy().into_owned());
                }
            }
        }

        let mut prefix_set = BTreeSet::new();
        if let Some(arr) = info.get("prefixes").and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                if item != "/" && Path::new(item).is_dir() {
                    prefix_set.insert(item.to_string());
                }
            }
        }
        if prefix_set.is_empty() {
            last_err = "bootstrap produced empty prefix set".to_string();
            continue;
        }

        let mut meta_set = BTreeSet::new();
        meta_set.insert("/".to_string());
        meta_set.insert(canonical_bin.to_string_lossy().into_owned());
        if let Some(parent) = canonical_bin.parent() {
            collect_ancestors(parent, &mut meta_set);
        }
        for pref in &prefix_set {
            collect_ancestors(Path::new(pref), &mut meta_set);
        }

        return Ok(PythonRuntime {
            canonical_bin,
            exec_literals: exec_set.into_iter().collect(),
            read_prefixes: prefix_set.into_iter().collect(),
            meta_literals: meta_set.into_iter().collect(),
        });
    }
    Err(last_err)
}

fn collect_ancestors(start: &Path, out: &mut BTreeSet<String>) {
    let mut cur = Some(start);
    while let Some(p) = cur {
        let s = p.to_string_lossy().into_owned();
        if s.is_empty() {
            break;
        }
        out.insert(s);
        cur = p.parent();
    }
}

fn escape_sb(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 统一 Seatbelt profile 构造函数：run_python_sandbox 与沙箱边界测试共用同一 profile。
/// 白名单 `(deny default)`，只放行解释器所需 exec/read、scratch 写与 `/dev/null` 写，显式断网。
fn build_seatbelt_profile(runtime: &PythonRuntime, scratch_canon: &Path) -> String {
    let mut lines = vec!["(version 1)".to_string(), "(deny default)".to_string()];
    let exec_lits: Vec<String> = runtime
        .exec_literals
        .iter()
        .map(|p| format!("(literal \"{}\")", escape_sb(p)))
        .collect();
    lines.push(format!("(allow process-exec {})", exec_lits.join(" ")));

    let meta_lits: Vec<String> = runtime
        .meta_literals
        .iter()
        .map(|p| format!("(literal \"{}\")", escape_sb(p)))
        .collect();
    lines.push(format!(
        "(allow file-read-metadata {})",
        meta_lits.join(" ")
    ));

    let mut read_parts: Vec<String> = vec![
        "(subpath \"/usr\")".to_string(),
        "(subpath \"/System\")".to_string(),
        "(subpath \"/Library\")".to_string(),
    ];
    for pref in &runtime.read_prefixes {
        let ep = escape_sb(pref);
        read_parts.push(format!("(subpath \"{ep}\")"));
        read_parts.push(format!("(literal \"{ep}\")"));
    }
    let scratch_str = escape_sb(&scratch_canon.to_string_lossy());
    read_parts.push(format!("(subpath \"{scratch_str}\")"));
    read_parts.push(format!("(literal \"{scratch_str}\")"));
    read_parts.push("(literal \"/\")".to_string());
    read_parts.push("(literal \"/dev/null\")".to_string());
    read_parts.push("(literal \"/dev/urandom\")".to_string());
    lines.push(format!("(allow file-read* {})", read_parts.join(" ")));
    lines.push(format!(
        "(allow file-write* (subpath \"{scratch_str}\") (literal \"{scratch_str}\") (literal \"/dev/null\"))"
    ));
    lines.push("(allow sysctl-read)".to_string());
    lines.push("(deny network*)".to_string());
    lines.join("\n")
}

struct TempStdoutStderr {
    stdout_path: PathBuf,
    stderr_path: PathBuf,
}

fn run_bounded(
    program: &Path,
    args: &[OsString],
    envs: &[(&str, &str)],
    timeout_ms: u64,
    work_dir: &Path,
) -> std::result::Result<BoundedOutput, String> {
    let io = TempStdoutStderr {
        stdout_path: work_dir.join("child.stdout"),
        stderr_path: work_dir.join("child.stderr"),
    };
    let out_file = fs::File::create(&io.stdout_path).map_err(|e| format!("stdout file: {e}"))?;
    let err_file = fs::File::create(&io.stderr_path).map_err(|e| format!("stderr file: {e}"))?;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {} failed: {e}", program.display()))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = fs::read(&io.stdout_path).unwrap_or_default();
                let stderr = fs::read(&io.stderr_path).unwrap_or_default();
                return Ok(BoundedOutput {
                    status,
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                });
            }
            Ok(None) => {
                if elapsed_ms(started) > timeout_ms {
                    kill_and_reap(&mut child);
                    return Err(format!("process timed out after {timeout_ms} ms"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(format!("try_wait failed: {err}"));
            }
        }
    }
}

fn kill_and_reap(child: &mut Child) {
    let pgid_arg = format!("-{}", child.id());
    let killed = Command::new("/bin/kill")
        .arg("-9")
        .arg(&pgid_arg)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !killed {
        let _ = child.kill();
    }
    let _ = child.wait();
}

fn child_rss_bytes(pid: u32) -> Option<u64> {
    let out = Command::new("/bin/ps")
        .arg("-o")
        .arg("rss=")
        .arg("-p")
        .arg(pid.to_string())
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let kb: u64 = text.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

fn canonical_or_self(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn zombie_pids_now(my_pid: &str) -> std::collections::BTreeSet<u32> {
        let out = Command::new("/bin/ps")
            .args(["-ax", "-o", "pid=,ppid=,stat="])
            .env_clear()
            .output()
            .expect("ps must run");
        let text = String::from_utf8_lossy(&out.stdout);
        let mut set = std::collections::BTreeSet::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let pid_s = parts.next().unwrap_or("");
            let ppid = parts.next().unwrap_or("");
            let stat = parts.next().unwrap_or("");
            if ppid == my_pid && stat.starts_with('Z') {
                if let Ok(pid) = pid_s.parse::<u32>() {
                    set.insert(pid);
                }
            }
        }
        set
    }

    /// 并行测试下邻居线程的子进程退出到被 wait 回收之间会短暂呈 Z 状态；
    /// 只有跨多次采样（间隔 250ms）仍持续存在的僵尸 PID 才是真实未回收泄漏。
    fn assert_no_zombie_children() {
        let my_pid = std::process::id().to_string();
        let mut persistent = zombie_pids_now(&my_pid);
        for _ in 0..3 {
            if persistent.is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            let now = zombie_pids_now(&my_pid);
            persistent.retain(|pid| now.contains(pid));
        }
        assert!(
            persistent.is_empty(),
            "found persistent unreaped zombie child PIDs: {persistent:?}"
        );
    }

    fn seatbelt_supported() -> bool {
        cfg!(target_os = "macos") && std::path::Path::new("/usr/bin/sandbox-exec").is_file()
    }

    /// Returns false (and skips Seatbelt execution tests) on platforms without sandbox-exec.
    fn require_seatbelt() -> bool {
        if !seatbelt_supported() {
            eprintln!(
                "skip Seatbelt execution test: /usr/bin/sandbox-exec unavailable on this platform"
            );
            return false;
        }
        true
    }

    #[test]
    fn sandbox_fails_closed_without_seatbelt_or_runs_when_available() {
        let src = "def solve(params):\n    return {\"v\": 1}\n";
        let res = run_python_sandbox(src, &serde_json::json!({}), &SandboxLimits::default());
        if !seatbelt_supported() {
            assert!(
                !res.ok,
                "sandbox must fail closed without Seatbelt: {res:?}"
            );
            assert!(!res.output.is_null() || res.error.is_some());
        } else {
            assert!(res.ok, "sandbox must succeed on macOS Seatbelt: {res:?}");
        }
    }

    #[test]
    fn sandbox_normal_addition_passes() {
        if !require_seatbelt() {
            return;
        }
        let source = "def solve(params):\n    return {\"sum\": params[\"a\"] + params[\"b\"]}\n";
        let res = run_python_sandbox(source, &json!({"a": 7, "b": 5}), &SandboxLimits::default());
        assert!(res.ok, "expected ok, got {res:?}");
        assert_eq!(res.output, json!({"sum": 12}));
        assert_eq!(res.error, None);
        assert_eq!(res.sandbox_backend, "seatbelt+ast+rlimit");
        assert!(res.duration_ms < 1500);
        assert!(audit_python_source(source).is_ok());
    }

    #[test]
    fn audit_rejects_dangerous_constructs_without_executing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("must_not_exist.marker");
        let marker_str = marker.to_string_lossy().replace('\\', "\\\\");

        let sources = vec![
            format!(
                "import os\ndef solve(params):\n    open('{marker_str}', 'w').write('x')\n    return 1\n"
            ),
            "import socket\ndef solve(params):\n    return 1\n".to_string(),
            "from os import path\ndef solve(params):\n    return 1\n".to_string(),
            format!("def solve(params):\n    __import__('os').system('touch {marker_str}')\n    return 1\n"),
            format!("def solve(params):\n    open('{marker_str}', 'w')\n    return 1\n"),
            "def solve(params):\n    return eval('1 + 1')\n".to_string(),
            "def solve(params):\n    return ().__class__.__bases__\n".to_string(),
            "def solve(params):\n    return params.__globals__\n".to_string(),
            "class Foo:\n    pass\ndef solve(params):\n    return 1\n".to_string(),
            "def solve(params):\n    global x\n    x = 1\n    return x\n".to_string(),
            "def solve(a, b):\n    return a + b\n".to_string(),
        ];

        for src in sources {
            assert!(
                audit_python_source(&src).is_err(),
                "audit should reject: {src}"
            );
            let res = run_python_sandbox(&src, &json!({}), &SandboxLimits::default());
            assert!(!res.ok, "sandbox must fail for rejected code: {src}");
            assert_eq!(res.sandbox_backend, "ast-audit");
        }
        assert!(!marker.exists(), "audited-rejected code must never execute");
        assert_no_zombie_children();
    }

    #[test]
    fn seatbelt_blocks_writes_reads_outside_scratch_and_network() {
        if !require_seatbelt() {
            return;
        }
        let runtime = python_runtime().expect("python runtime resolves");
        let dir = tempfile::tempdir().unwrap();
        let scratch = fs::canonicalize(dir.path()).unwrap();

        // 外部“HOME”目录与外部写入目标均在 scratch 之外（临时目录，测试后自动删除）。
        let outside_home = tempfile::tempdir().unwrap();
        let home_canon = fs::canonicalize(outside_home.path()).unwrap();
        let secret_path = home_canon.join("canary_secret.txt");
        fs::write(&secret_path, "CANARY_SECRET_12345").unwrap();
        let outside_target = home_canon.join("forbidden_write.txt");

        let profile = build_seatbelt_profile(runtime, &scratch);

        // 对照组：scratch 内写入必须成功，证明 probe 本身在沙箱内可正常工作。
        let inside_target = scratch.join("inside_ok.txt");
        let ok_probe = format!(
            "with open(r'{}', 'w') as f:\n    f.write('ok')\n",
            inside_target.display()
        );
        let ok_out = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(&profile)
            .arg(&runtime.canonical_bin)
            .arg("-I")
            .arg("-S")
            .arg("-c")
            .arg(&ok_probe)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home_canon)
            .output()
            .unwrap();
        assert!(
            ok_out.status.success(),
            "inside-scratch write should pass: {}",
            String::from_utf8_lossy(&ok_out.stderr)
        );
        assert_eq!(fs::read_to_string(&inside_target).unwrap(), "ok");

        // 1. 写 scratch 外路径必须被 Seatbelt 拒绝。
        let write_probe = format!(
            "with open(r'{}', 'w') as f:\n    f.write('bad')\n",
            outside_target.display()
        );
        let w_out = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(&profile)
            .arg(&runtime.canonical_bin)
            .arg("-I")
            .arg("-S")
            .arg("-c")
            .arg(&write_probe)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home_canon)
            .output()
            .unwrap();
        assert!(!w_out.status.success(), "write outside scratch must fail");
        assert!(String::from_utf8_lossy(&w_out.stderr).contains("PermissionError"));
        assert!(!outside_target.exists());

        // 2. 读 $HOME 下文件必须被 Seatbelt 拒绝。
        let read_probe = "import os\nwith open(os.path.join(os.environ['HOME'], 'canary_secret.txt')) as f:\n    print(f.read())\n";
        let r_out = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(&profile)
            .arg(&runtime.canonical_bin)
            .arg("-I")
            .arg("-S")
            .arg("-c")
            .arg(read_probe)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home_canon)
            .output()
            .unwrap();
        assert!(!r_out.status.success(), "read $HOME file must fail");
        assert!(!String::from_utf8_lossy(&r_out.stdout).contains("CANARY_SECRET_12345"));
        assert!(String::from_utf8_lossy(&r_out.stderr).contains("PermissionError"));

        // 3. 网络连接必须被 Seatbelt 拒绝。
        let net_probe =
            "import socket\ns = socket.socket()\ns.settimeout(1)\ns.connect(('127.0.0.1', 9))\n";
        let n_out = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(&profile)
            .arg(&runtime.canonical_bin)
            .arg("-I")
            .arg("-S")
            .arg("-c")
            .arg(net_probe)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(!n_out.status.success(), "network connect must be denied");
        assert!(String::from_utf8_lossy(&n_out.stderr).contains("PermissionError"));
    }

    #[test]
    fn infinite_loop_times_out_and_reaps_process_group() {
        if !require_seatbelt() {
            return;
        }
        let source = "def solve(params):\n    while True:\n        pass\n";
        assert!(
            audit_python_source(source).is_ok(),
            "while True must pass AST"
        );
        let limits = SandboxLimits {
            timeout_ms: 300,
            cpu_secs: 2,
            memory_mb: 256,
            max_output_bytes: 262_144,
        };
        let started = Instant::now();
        let res = run_python_sandbox(source, &json!({}), &limits);
        let wall = started.elapsed().as_millis() as u64;
        assert!(!res.ok, "infinite loop must fail");
        assert_eq!(res.sandbox_backend, "seatbelt+ast+rlimit");
        assert!(
            (280..2000).contains(&wall),
            "unexpected wall time: {wall} ms"
        );
        assert!(res.error.as_deref().unwrap_or("").contains("timeout"));
        assert_no_zombie_children();
    }

    #[test]
    fn memory_bomb_fails_fast() {
        if !require_seatbelt() {
            return;
        }
        let source =
            "def solve(params):\n    x = []\n    while True:\n        x.append([0] * 200000)\n";
        let limits = SandboxLimits {
            timeout_ms: 8000,
            cpu_secs: 10,
            memory_mb: 96,
            max_output_bytes: 262_144,
        };
        let started = Instant::now();
        let res = run_python_sandbox(source, &json!({}), &limits);
        let wall = started.elapsed().as_millis() as u64;
        assert!(!res.ok, "memory bomb must fail: {res:?}");
        assert_eq!(res.sandbox_backend, "seatbelt+ast+rlimit");
        assert!(wall < 4000, "memory bomb took too long: {wall} ms");
        assert_no_zombie_children();
    }

    #[test]
    fn malicious_params_are_echoed_verbatim_and_not_executed() {
        if !require_seatbelt() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("injected_marker_file");
        let marker_path = marker.to_string_lossy().to_string();
        let evil_text = format!("\"']); import os; open(r'{marker_path}', 'w').write('pwned'); #");
        let evil_expr = format!("__import__('os').system('touch {marker_path}')");
        let params = json!({"text": evil_text, "expr": evil_expr, "nested": {"q": "'\"\\"}});

        let source = "def solve(params):\n    return {\"text\": params[\"text\"], \"expr\": params[\"expr\"], \"nested\": params[\"nested\"]}\n";
        let res = run_python_sandbox(source, &params, &SandboxLimits::default());
        assert!(res.ok, "echo should succeed: {res:?}");
        assert_eq!(res.output, params);
        assert!(!marker.exists(), "params string must never be evaluated");
    }

    #[test]
    fn sandbox_runtime_exception_and_oversized_output_fail_cleanly() {
        if !require_seatbelt() {
            return;
        }
        let div_zero = "def solve(params):\n    return 1 / params[\"x\"]\n";
        let r1 = run_python_sandbox(div_zero, &json!({"x": 0}), &SandboxLimits::default());
        assert!(!r1.ok);
        assert!(r1
            .error
            .as_deref()
            .unwrap_or("")
            .contains("ZeroDivisionError"));
        assert_eq!(r1.sandbox_backend, "seatbelt+ast+rlimit");

        let big = "def solve(params):\n    return [0] * 50000\n";
        let tight = SandboxLimits {
            timeout_ms: 1500,
            cpu_secs: 2,
            memory_mb: 256,
            max_output_bytes: 1024,
        };
        let r2 = run_python_sandbox(big, &json!({}), &tight);
        assert!(!r2.ok, "output exceeding max_output_bytes must be rejected");
        assert_eq!(r2.sandbox_backend, "seatbelt+ast+rlimit");
    }
}
