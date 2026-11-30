use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const PARITY_VALUE: &str = "configured-value";

#[derive(Debug, PartialEq, Eq)]
pub struct StdioObservation {
    pub methods: Vec<String>,
    pub all_lf: bool,
    pub cwd_matches: bool,
    pub value: Option<String>,
    pub home_present: Option<bool>,
    pub eof: bool,
}

pub fn fixture_command(mode: &str) -> (String, Vec<String>) {
    (
        python_executable(),
        vec![
            format!(
                "{}/tests/support/fixtures/stdio.py",
                env!("CARGO_MANIFEST_DIR")
            ),
            mode.to_owned(),
        ],
    )
}

pub fn parity_env(log: &Path) -> HashMap<String, String> {
    HashMap::from([
        (
            "PI_MCP_PARITY_LOG".to_owned(),
            log.to_string_lossy().into_owned(),
        ),
        ("PI_MCP_PARITY_VALUE".to_owned(), PARITY_VALUE.to_owned()),
    ])
}

pub fn lifecycle_env(log: &Path) -> HashMap<String, String> {
    HashMap::from([(
        "PI_MCP_LIFECYCLE_LOG".to_owned(),
        log.to_string_lossy().into_owned(),
    )])
}

pub async fn process_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static PROCESS_TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    PROCESS_TEST_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

pub async fn wait_for_stage(log: &Path, stage: &str) {
    let marker = format!("stage={stage}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if std::fs::read_to_string(log)
                .is_ok_and(|text| text.lines().any(|line| line == marker))
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stdio fixture did not reach {stage}"));
}

pub fn stage_recorded(log: &Path, stage: &str) -> bool {
    let marker = format!("stage={stage}");
    std::fs::read_to_string(log).is_ok_and(|text| text.lines().any(|line| line == marker))
}

pub fn recorded_usize(log: &Path, key: &str) -> usize {
    let prefix = format!("{key}=");
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("stdio fixture did not record {key}"))
        .parse()
        .unwrap()
}

pub async fn wait_for_process_exit(log: &Path) {
    assert!(
        wait_for_process_exit_within(log, std::time::Duration::from_secs(8)).await,
        "stdio fixture process exit"
    );
}

pub async fn wait_for_process_exit_within(log: &Path, timeout: std::time::Duration) -> bool {
    wait_for_stage(log, "started").await;
    let pid = fixture_pid(log);
    tokio::time::timeout(timeout, async {
        loop {
            if !process_alive(&pid) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

pub async fn terminate_fixture(log: &Path) {
    let pid = fixture_pid(log);
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(status.success() || !process_alive(&pid));
    wait_for_process_exit(log).await;
}

pub async fn wait_for_descendant_exit_within(log: &Path, timeout: std::time::Duration) -> bool {
    wait_for_stage(log, "descendant-started").await;
    let pid = recorded_usize(log, "descendant-pid").to_string();
    tokio::time::timeout(timeout, async {
        loop {
            if !process_alive(&pid) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

pub async fn terminate_descendant(log: &Path) {
    let pid = recorded_usize(log, "descendant-pid").to_string();
    if process_alive(&pid) {
        let status = std::process::Command::new("kill")
            .args(["-KILL", &pid])
            .status()
            .unwrap();
        assert!(status.success() || !process_alive(&pid));
    }
    assert!(
        wait_for_descendant_exit_within(log, std::time::Duration::from_secs(3)).await,
        "stdio fixture descendant exit"
    );
}

fn fixture_pid(log: &Path) -> String {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("pid="))
        .unwrap()
        .to_owned()
}

fn process_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

pub fn read_observation(log: &Path, expected_cwd: &Path) -> StdioObservation {
    let text = std::fs::read_to_string(log).unwrap();
    let mut methods = Vec::new();
    let mut all_lf = true;
    let mut cwd = None::<PathBuf>;
    let mut value = None;
    let mut home_present = None;
    let mut eof = false;
    for line in text.lines() {
        if let Some(recorded) = line.strip_prefix("method=") {
            let (method, lf) = recorded.split_once(";lf=").unwrap();
            methods.push(method.to_owned());
            all_lf &= lf == "1";
        } else if let Some(recorded) = line.strip_prefix("cwd=") {
            cwd = Some(PathBuf::from(recorded));
        } else if let Some(recorded) = line.strip_prefix("value=") {
            value = Some(recorded.to_owned());
        } else if let Some(recorded) = line.strip_prefix("home=") {
            home_present = Some(recorded == "1");
        } else if line == "eof=1" {
            eof = true;
        }
    }
    let cwd_matches = cwd
        .as_deref()
        .and_then(|cwd| std::fs::canonicalize(cwd).ok())
        == std::fs::canonicalize(expected_cwd).ok();
    StdioObservation {
        methods,
        all_lf,
        cwd_matches,
        value,
        home_present,
        eof,
    }
}

fn python_executable() -> String {
    static PYTHON: OnceLock<String> = OnceLock::new();
    PYTHON
        .get_or_init(|| {
            let output = std::process::Command::new("python3")
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
                .unwrap();
            assert!(output.status.success(), "python3 executable lookup failed");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        })
        .clone()
}
