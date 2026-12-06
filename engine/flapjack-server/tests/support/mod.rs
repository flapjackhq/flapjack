#![allow(dead_code)]

//! Stub summary for engine/flapjack-server/tests/support/mod.rs.
use assert_cmd::Command;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc;
#[cfg(test)]
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const AUTO_PORT_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const AUTO_PORT_HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Wall-clock ceiling for one HTTP request, transient-read retries included, when
/// the caller owns no deadline of its own. Callers that do own one
/// (`wait_for_health`, `wait_for_task_published_at`) pass it down instead, so a
/// single request can neither outlive that deadline nor delay its next check.
const DEFAULT_HTTP_REQUEST_BUDGET: Duration = Duration::from_secs(4);
/// Sockets reject a zero read timeout, so a nearly spent budget still gets the
/// smallest usable attempt window.
const MIN_HTTP_READ_TIMEOUT: Duration = Duration::from_millis(10);
const FLAPJACK_AMBIENT_ENV_VARS: [&str; 26] = [
    "FLAPJACK_ADMIN_KEY",
    "FLAPJACK_NO_AUTH",
    "FLAPJACK_ENV",
    "FLAPJACK_BIND_ADDR",
    "FLAPJACK_SSL_CERT_PATH",
    "FLAPJACK_SSL_KEY_PATH",
    "FLAPJACK_ALLOW_NO_AUTH_PUBLIC_BIND",
    "FLAPJACK_PORT",
    "FLAPJACK_DATA_DIR",
    "FLAPJACK_NODE_ID",
    "FLAPJACK_PEERS",
    "FLAPJACK_BOOTSTRAP_PEER",
    "FLAPJACK_ADVERTISE_ADDR",
    "FLAPJACK_REPLICATION_API_KEY",
    "FLAPJACK_ALLOW_CLEARTEXT_REPLICATION_PEERS",
    "FLAPJACK_ALLOW_UNAUTHENTICATED_REPLICATION_PEERS",
    "FLAPJACK_IDEMPOTENCY_TTL_SECS",
    "FLAPJACK_IDEMPOTENCY_PERSISTENT",
    "FLAPJACK_IDEMPOTENCY_PERSIST",
    "FLAPJACK_MAX_CONCURRENT_WRITERS",
    "FLAPJACK_WRITE_DURABLE_TIMEOUT_MS",
    "FLAPJACK_WRITE_QUEUE_BATCH_SIZE",
    "FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS",
    "FLAPJACK_WRITE_QUEUE_CHANNEL_CAPACITY",
    "FLAPJACK_WRITE_QUEUE_START_DELAY_MS",
    "FLAPJACK_TEST_ALGOLIA_BASE_URL",
];

pub(crate) fn flapjack_cmd() -> Command {
    let mut command = Command::cargo_bin("flapjack").unwrap();
    strip_flapjack_ambient_env_from_assert_cmd(&mut command);
    command
}

pub(crate) fn flapjack_cmd_executable() -> PathBuf {
    flapjack_cmd().get_program().into()
}

pub(crate) fn server_spawn_executable() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_flapjack"))
}

pub(crate) fn flapjack_process_command() -> std::process::Command {
    let mut command = std::process::Command::new(server_spawn_executable());
    strip_flapjack_ambient_env_from_process_command(&mut command);
    command
}

fn with_each_flapjack_ambient_env_var(mut apply: impl FnMut(&str)) {
    for env_var in FLAPJACK_AMBIENT_ENV_VARS {
        apply(env_var);
    }
}

fn strip_flapjack_ambient_env_from_assert_cmd(command: &mut Command) {
    with_each_flapjack_ambient_env_var(|env_var| {
        command.env_remove(env_var);
    });
}

fn strip_flapjack_ambient_env_from_process_command(command: &mut std::process::Command) {
    with_each_flapjack_ambient_env_var(|env_var| {
        command.env_remove(env_var);
    });
}

#[cfg(test)]
mod tests {
    use super::{
        classify_task_poll_response, flapjack_process_command, http_request_before_deadline,
        http_request_with_headers_and_budget, is_transient_http_transport_error,
        read_http_response, with_each_flapjack_ambient_env_var, HttpRequestBudget,
        HttpResponseReader, TaskPollOutcome, DEFAULT_HTTP_READ_TIMEOUT,
        DEFAULT_HTTP_REQUEST_BUDGET, FLAPJACK_AMBIENT_ENV_VARS, MIN_HTTP_READ_TIMEOUT,
    };
    use serde_json::json;
    use std::io::{Error, ErrorKind, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{atomic::Ordering, mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn with_each_flapjack_ambient_env_var_visits_each_env_var_once_in_order() {
        let mut seen = Vec::new();
        with_each_flapjack_ambient_env_var(|env_var| seen.push(env_var.to_string()));

        assert_eq!(
            seen,
            FLAPJACK_AMBIENT_ENV_VARS
                .iter()
                .map(|env_var| env_var.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn flapjack_process_command_removes_ambient_topology_and_credentials() {
        let command = flapjack_process_command();
        let removals = command
            .get_envs()
            .filter_map(|(name, value)| value.is_none().then_some(name))
            .collect::<Vec<_>>();

        for expected in [
            "FLAPJACK_NODE_ID",
            "FLAPJACK_PEERS",
            "FLAPJACK_BOOTSTRAP_PEER",
            "FLAPJACK_ADVERTISE_ADDR",
            "FLAPJACK_REPLICATION_API_KEY",
            "FLAPJACK_ALLOW_CLEARTEXT_REPLICATION_PEERS",
            "FLAPJACK_ALLOW_UNAUTHENTICATED_REPLICATION_PEERS",
        ] {
            assert!(
                removals.iter().any(|name| *name == expected),
                "flapjack process command must remove ambient {expected}"
            );
        }
    }

    #[test]
    fn classify_task_poll_response_reports_published_tasks() {
        let outcome = classify_task_poll_response(
            7,
            &json!({
                "status": "published",
                "pendingTask": false
            }),
        );

        assert_eq!(outcome, TaskPollOutcome::Published);
    }

    #[test]
    fn classify_task_poll_response_keeps_pending_tasks_polling() {
        let outcome = classify_task_poll_response(
            7,
            &json!({
                "status": "processing",
                "pendingTask": true
            }),
        );

        assert_eq!(outcome, TaskPollOutcome::Pending);
    }

    /// TODO: Document classify_task_poll_response_surfaces_terminal_failures.
    #[test]
    fn classify_task_poll_response_surfaces_terminal_failures() {
        let outcome = classify_task_poll_response(
            7,
            &json!({
                "status": "failed",
                "pendingTask": false,
                "error": "disk full"
            }),
        );

        match outcome {
            TaskPollOutcome::TerminalFailure(message) => {
                assert!(message.contains("failed"));
                assert!(message.contains("disk full"));
            }
            other => panic!("expected terminal failure outcome, got {other:?}"),
        }
    }

    /// TODO: Document classify_task_poll_response_rejects_malformed_payloads.
    #[test]
    fn classify_task_poll_response_rejects_malformed_payloads() {
        let outcome = classify_task_poll_response(
            7,
            &json!({
                "error": "missing task fields"
            }),
        );

        match outcome {
            TaskPollOutcome::TerminalFailure(message) => {
                assert!(message.contains("malformed task payload"));
                assert!(message.contains("missing task fields"));
            }
            other => panic!("expected malformed payload failure, got {other:?}"),
        }
    }

    #[test]
    fn transient_task_poll_transport_errors_are_retryable() {
        assert!(is_transient_http_transport_error(
            "failed reading response from 127.0.0.1:44051: Resource temporarily unavailable (os error 11)"
        ));
        assert!(is_transient_http_transport_error(
            "failed to connect to 127.0.0.1:44051: Connection refused (os error 61)"
        ));
        assert!(!is_transient_http_transport_error(
            "invalid HTTP response from 127.0.0.1: garbage"
        ));
    }

    #[test]
    fn read_http_response_retries_a_transient_read_on_the_same_connection() {
        let mut reader = TransientThenResponse::new(
            ErrorKind::TimedOut,
            b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok",
        );

        let response = read_http_response(
            &mut reader,
            "fixture",
            HttpRequestBudget::lasting(DEFAULT_HTTP_REQUEST_BUDGET),
        )
        .expect("a transient read timeout must retry on the original connection");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "ok");
        assert_eq!(
            reader.transient_errors_seen(),
            1,
            "fixture must prove the retry path was actually exercised"
        );
    }

    #[test]
    fn read_http_response_stops_retrying_once_the_budget_cannot_absorb_an_attempt() {
        let mut reader = TransientThenResponse::new(
            ErrorKind::TimedOut,
            b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok",
        );

        let error = read_http_response(
            &mut reader,
            "fixture",
            HttpRequestBudget::single_attempt(Duration::from_millis(50)),
        )
        .expect_err("a spent retry budget must surface the transient read error");

        assert!(
            error.contains("failed reading response from fixture"),
            "unexpected error: {error}"
        );
        assert_eq!(
            reader.transient_errors_seen(),
            1,
            "a spent retry budget must not start another read attempt"
        );
    }

    #[test]
    fn default_http_request_budget_allows_a_full_transient_read_retry() {
        let connection_and_write_overhead = Duration::from_millis(50);
        let first_attempt_started =
            Instant::now() - DEFAULT_HTTP_READ_TIMEOUT - connection_and_write_overhead;
        let budget =
            HttpRequestBudget::lasting_from(first_attempt_started, DEFAULT_HTTP_REQUEST_BUDGET);

        assert_eq!(budget.attempt_timeout(), DEFAULT_HTTP_READ_TIMEOUT);
        let retry_timeout = budget.retry_attempt_timeout().expect(
            "the default budget must start a retry after one full read timeout plus request overhead"
        );
        assert!(
            retry_timeout < DEFAULT_HTTP_READ_TIMEOUT,
            "the retry timeout must shrink to fit the remaining request budget"
        );
        assert!(
            retry_timeout > MIN_HTTP_READ_TIMEOUT,
            "the remaining default budget must provide a meaningful retry window"
        );
    }

    #[test]
    fn caller_deadline_budget_neither_outlives_nor_delays_the_deadline_check() {
        let built_at = Instant::now();
        let near_deadline = built_at + Duration::from_millis(300);
        let near = HttpRequestBudget::until(near_deadline);
        assert!(
            built_at + near.attempt_timeout() <= near_deadline,
            "a read attempt must fit inside the caller's remaining time"
        );
        assert!(
            near.deadline.expect("bounded budget must have a deadline") <= near_deadline,
            "retries must stop by the deadline the caller owns"
        );

        let far = HttpRequestBudget::until(built_at + Duration::from_secs(30));
        assert!(
            far.deadline.expect("bounded budget must have a deadline")
                <= Instant::now() + DEFAULT_HTTP_REQUEST_BUDGET,
            "a far deadline must still return control for the caller's own timeout check"
        );
    }

    #[test]
    fn explicit_read_timeout_budget_never_retries() {
        let budget = HttpRequestBudget::single_attempt(Duration::from_secs(10));

        assert_eq!(budget.attempt_timeout(), Duration::from_secs(10));
        assert!(budget.retry_attempt_timeout().is_none());
    }

    #[test]
    fn default_http_request_preserves_connection_across_transient_read_timeout() {
        const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(100);
        // Long enough that the client observes several read timeouts even when it
        // is descheduled, so the retry path is exercised rather than raced past.
        const RESPONSE_DELAY: Duration = Duration::from_millis(400);

        let listener = TcpListener::bind("127.0.0.1:0")
            .expect("transient-read fixture must bind a loopback port");
        let bind_addr = listener
            .local_addr()
            .expect("transient-read fixture must report its address")
            .to_string();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener
                .accept()
                .expect("transient-read fixture must accept one request");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("transient-read fixture must bound request-header reads");
            let request = read_complete_request_headers(&mut stream);
            assert!(
                request.starts_with("GET /delayed HTTP/1.0"),
                "fixture must receive the expected request before delaying its response: {request}"
            );

            thread::sleep(RESPONSE_DELAY);
            stream
                .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .expect("transient-read fixture must answer the retried read");
        });

        let transient_read_retries = Arc::new(super::AtomicUsize::new(0));
        let budget =
            HttpRequestBudget::new(Instant::now() + Duration::from_secs(2), ATTEMPT_TIMEOUT)
                .with_transient_read_observer(Arc::clone(&transient_read_retries));
        let response =
            http_request_with_headers_and_budget(&bind_addr, "GET", "/delayed", &[], None, budget)
                .expect("a transient read timeout must retry on the original connection");

        assert_eq!(response.status, 200);
        assert_eq!(response.body, "ok");
        assert!(
            transient_read_retries.load(Ordering::SeqCst) > 0,
            "the loopback fixture must observe a transient read before accepting the response"
        );
        server.join().expect("transient-read fixture must finish");
    }

    #[test]
    fn http_request_before_deadline_returns_before_the_caller_deadline() {
        const DEADLINE_SLACK: Duration = Duration::from_millis(200);

        let listener =
            TcpListener::bind("127.0.0.1:0").expect("silent fixture must bind a loopback port");
        let bind_addr = listener
            .local_addr()
            .expect("silent fixture must report its address")
            .to_string();

        // Hold the connection open, unanswered, for the whole request so only the
        // caller's deadline can end it.
        let (release_fixture, fixture_released) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (held_stream, _) = listener
                .accept()
                .expect("silent fixture must accept one request");
            fixture_released.recv().ok();
            drop(held_stream);
        });

        let deadline = Instant::now() + Duration::from_millis(300);
        let error = http_request_before_deadline(&bind_addr, "GET", "/never", None, deadline)
            .expect_err("a silent server must surface a read timeout");

        assert!(
            error.contains("failed reading response"),
            "unexpected error: {error}"
        );
        assert!(
            Instant::now() <= deadline + DEADLINE_SLACK,
            "a request must not retry past the deadline its caller owns"
        );
        drop(release_fixture);
        server.join().expect("silent fixture must finish");
    }

    fn read_complete_request_headers(stream: &mut TcpStream) -> String {
        let mut request = Vec::new();
        // Read in small chunks so valid TCP segmentation cannot make the
        // request-line assertion depend on a single read returning everything.
        let mut chunk = [0_u8; 8];
        loop {
            let bytes_read = stream
                .read(&mut chunk)
                .expect("fixture must receive request headers");
            assert!(
                bytes_read > 0,
                "client must not close before sending complete request headers"
            );
            request.extend_from_slice(&chunk[..bytes_read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                return String::from_utf8(request).expect("request headers must be UTF-8");
            }
        }
    }

    struct TransientThenResponse {
        transient_error: ErrorKind,
        response: &'static [u8],
        offset: usize,
        transient_errors_seen: usize,
    }

    impl TransientThenResponse {
        fn new(transient_error: ErrorKind, response: &'static [u8]) -> Self {
            Self {
                transient_error,
                response,
                offset: 0,
                transient_errors_seen: 0,
            }
        }

        fn transient_errors_seen(&self) -> usize {
            self.transient_errors_seen
        }
    }

    impl Read for TransientThenResponse {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.transient_errors_seen == 0 {
                self.transient_errors_seen += 1;
                return Err(Error::from(self.transient_error));
            }
            if self.offset == self.response.len() {
                return Ok(0);
            }
            let bytes_to_copy = buffer.len().min(self.response.len() - self.offset);
            buffer[..bytes_to_copy]
                .copy_from_slice(&self.response[self.offset..self.offset + bytes_to_copy]);
            self.offset += bytes_to_copy;
            Ok(bytes_to_copy)
        }
    }

    impl HttpResponseReader for TransientThenResponse {
        fn set_response_read_timeout(&self, _timeout: Duration) -> std::io::Result<()> {
            Ok(())
        }
    }
}

pub(crate) fn assert_startup_timeout_reaps_child_before_running_server_exists() {
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sleep child should spawn");

    let startup_result = panic::catch_unwind(AssertUnwindSafe(|| {
        wait_for_auto_port_ready_or_reap_child(
            &mut child,
            Duration::from_millis(1),
            Duration::from_secs(1),
        );
    }));

    assert!(
        startup_result.is_err(),
        "startup wait should panic when no banner arrives"
    );
    let exited = wait_for_child_exit(&mut child, Duration::from_secs(1));
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        exited,
        "startup failure must reap the child before RunningServer owns it"
    );
}

fn wait_for_child_exit(child: &mut std::process::Child, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() <= timeout {
        if child
            .try_wait()
            .expect("child status should be observable")
            .is_some()
        {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

pub(crate) struct TempDir(std::path::PathBuf);

impl TempDir {
    pub(crate) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{}_{}", name, unique_suffix()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }

    pub(crate) fn root(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be after unix epoch")
        .as_nanos();
    format!("{}_{}", std::process::id(), nanos)
}

pub(crate) struct RunningServer {
    child: Child,
    bind_addr: String,
}

#[derive(Debug, PartialEq, Eq)]
enum TaskPollOutcome {
    Pending,
    Published,
    TerminalFailure(String),
}

impl RunningServer {
    pub(crate) fn spawn_no_auth_auto_port(data_dir: &str) -> Self {
        Self::spawn_auto_port(data_dir, true)
    }

    pub(crate) fn spawn_no_auth_fixed_port(data_dir: &str) -> Self {
        let bind_addr = allocate_ephemeral_bind_addr();
        Self::spawn_fixed_bind_addr(data_dir, true, &bind_addr)
    }

    pub(crate) fn spawn_auth_auto_port(data_dir: &str) -> Self {
        Self::spawn_auto_port(data_dir, false)
    }

    pub(crate) fn spawn_auth_auto_port_with_env(
        data_dir: &str,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let (child, bind_addr) = Self::start_auto_port_process_with_env(data_dir, false, extra_env);
        Self { child, bind_addr }
    }

    pub(crate) fn spawn_no_auth_auto_port_with_persistent_idempotency(
        data_dir: &str,
        ttl: Duration,
    ) -> Self {
        let env = persistent_idempotency_env(ttl);
        let (child, bind_addr) = Self::start_auto_port_process_with_env(data_dir, true, &env);
        Self { child, bind_addr }
    }

    pub(crate) fn spawn_no_auth_auto_port_with_env(
        data_dir: &str,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let (child, bind_addr) = Self::start_auto_port_process_with_env(data_dir, true, extra_env);
        Self { child, bind_addr }
    }

    fn spawn_auto_port(data_dir: &str, no_auth: bool) -> Self {
        let (child, bind_addr) = Self::start_auto_port_process(data_dir, no_auth);
        Self { child, bind_addr }
    }

    fn spawn_fixed_bind_addr(data_dir: &str, no_auth: bool, bind_addr: &str) -> Self {
        let child = Self::start_fixed_bind_addr_process(data_dir, no_auth, bind_addr);
        Self {
            child,
            bind_addr: bind_addr.to_string(),
        }
    }

    fn start_auto_port_process(data_dir: &str, no_auth: bool) -> (Child, String) {
        let mut child =
            spawn_flapjack_auto_port_process(data_dir, no_auth, Stdio::piped(), Stdio::piped());

        let bind_addr = wait_for_auto_port_ready_or_reap_child(
            &mut child,
            AUTO_PORT_STARTUP_TIMEOUT,
            AUTO_PORT_HEALTH_TIMEOUT,
        );

        (child, bind_addr)
    }

    /// TODO: Document RunningServer.start_auto_port_process_with_env.
    fn start_auto_port_process_with_env(
        data_dir: &str,
        no_auth: bool,
        extra_env: &[(&str, &str)],
    ) -> (Child, String) {
        let mut child = spawn_flapjack_auto_port_process_with_env(
            data_dir,
            no_auth,
            extra_env,
            Stdio::piped(),
            Stdio::piped(),
        );
        let bind_addr = wait_for_auto_port_ready_or_reap_child(
            &mut child,
            AUTO_PORT_STARTUP_TIMEOUT,
            AUTO_PORT_HEALTH_TIMEOUT,
        );
        (child, bind_addr)
    }

    fn start_fixed_bind_addr_process(data_dir: &str, no_auth: bool, bind_addr: &str) -> Child {
        let child = spawn_flapjack_process(
            data_dir,
            no_auth,
            Some(bind_addr),
            Stdio::null(),
            Stdio::null(),
        );
        wait_for_health(bind_addr, AUTO_PORT_HEALTH_TIMEOUT);
        child
    }

    pub(crate) fn bind_addr(&self) -> &str {
        &self.bind_addr
    }

    pub(crate) fn add_documents_batch(&self, index_name: &str, payload: Value) -> i64 {
        add_documents_batch_at(self.bind_addr(), index_name, payload)
    }

    /// TODO: Document RunningServer.wait_for_task_published.
    pub(crate) fn wait_for_task_published(
        &self,
        index_name: &str,
        task_id: i64,
        timeout: Duration,
    ) -> Value {
        wait_for_task_published_at(self.bind_addr(), index_name, task_id, timeout)
    }

    pub(crate) fn search(&self, index_name: &str, payload: Value) -> Value {
        let path = format!("/1/indexes/{index_name}/query");
        let response = http_json_request(self.bind_addr(), "POST", &path, &payload);
        assert_eq!(
            response.status, 200,
            "search should return HTTP 200, got {} with body {}",
            response.status, response.body
        );
        response.body
    }

    pub(crate) fn kill_and_restart_no_auth_auto_port(&mut self, data_dir: &str) {
        self.kill_child();
        let (child, bind_addr) = Self::start_auto_port_process(data_dir, true);
        self.child = child;
        self.bind_addr = bind_addr;
    }

    pub(crate) fn kill_and_restart_no_auth_auto_port_with_env(
        &mut self,
        data_dir: &str,
        extra_env: &[(&str, &str)],
    ) {
        self.kill_child();
        let (child, bind_addr) = Self::start_auto_port_process_with_env(data_dir, true, extra_env);
        self.child = child;
        self.bind_addr = bind_addr;
    }

    pub(crate) fn kill_and_restart_no_auth_auto_port_with_persistent_idempotency(
        &mut self,
        data_dir: &str,
        ttl: Duration,
    ) {
        self.kill_child();
        let env = persistent_idempotency_env(ttl);
        let (child, bind_addr) = Self::start_auto_port_process_with_env(data_dir, true, &env);
        self.child = child;
        self.bind_addr = bind_addr;
    }

    pub(crate) fn kill_and_restart_auth_auto_port_with_env(
        &mut self,
        data_dir: &str,
        extra_env: &[(&str, &str)],
    ) {
        self.kill_child();
        let (child, bind_addr) = Self::start_auto_port_process_with_env(data_dir, false, extra_env);
        self.child = child;
        self.bind_addr = bind_addr;
    }

    pub(crate) fn kill_and_restart_no_auth_same_bind_addr(&mut self, data_dir: &str) {
        self.kill_child();
        // Reusing the same bind address keeps background writers pointed at a stable
        // endpoint while the test proves restart behavior under active traffic.
        thread::sleep(Duration::from_millis(100));
        self.child = Self::start_fixed_bind_addr_process(data_dir, true, &self.bind_addr);
    }

    /// Signal this owned process and wait for its actual service exit result.
    #[cfg(unix)]
    pub(crate) fn shutdown(&mut self, timeout: Duration) -> std::process::ExitStatus {
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) },
            0,
            "SIGTERM should reach the owned test server"
        );
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("server status should poll") {
                return status;
            }
            assert!(
                started.elapsed() < timeout,
                "server did not shut down in time"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn kill_child(&mut self) {
        kill_and_wait_child(&mut self.child);
    }

    /// SIGKILL now; `between` runs while no server owns the folder (to read
    /// the crash image); then a fresh server starts on it.
    pub(crate) fn kill_inspect_and_restart_no_auth_auto_port(
        &mut self,
        data_dir: &str,
        between: impl FnOnce(),
    ) {
        self.kill_child();
        between();
        let (child, bind_addr) = Self::start_auto_port_process(data_dir, true);
        self.child = child;
        self.bind_addr = bind_addr;
    }

    /// Another flapjack build (an earlier release) serving this folder.
    pub(crate) fn spawn_no_auth_auto_port_with_executable(
        executable: &Path,
        data_dir: &str,
    ) -> Self {
        let mut command = std::process::Command::new(executable);
        strip_flapjack_ambient_env_from_process_command(&mut command);
        let mut child = command
            .args(["--no-auth", "--auto-port", "--data-dir", data_dir])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn the other flapjack build");
        let bind_addr = wait_for_auto_port_ready_or_reap_child(
            &mut child,
            AUTO_PORT_STARTUP_TIMEOUT,
            AUTO_PORT_HEALTH_TIMEOUT,
        );
        Self { child, bind_addr }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.kill_child();
    }
}

/// Boot the auth-enabled server on an auto-assigned port, wait until it is
/// serving `/health`, then stop it. Extra env vars let startup-path tests
/// exercise one-shot boot behavior without relying on fixed sleep/timeout
/// windows.
pub(crate) fn run_auth_auto_port_startup_once(data_dir: &str, extra_env: &[(&str, &str)]) {
    let mut child = spawn_flapjack_auto_port_process_with_env(
        data_dir,
        false,
        extra_env,
        Stdio::piped(),
        Stdio::piped(),
    );
    let _ = wait_for_auto_port_ready_or_reap_child(
        &mut child,
        AUTO_PORT_STARTUP_TIMEOUT,
        AUTO_PORT_HEALTH_TIMEOUT,
    );
    kill_and_wait_child(&mut child);
}

#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: String,
}

/// TODO: Document spawn_flapjack_auto_port_process.
pub(crate) fn spawn_flapjack_auto_port_process(
    data_dir: &str,
    no_auth: bool,
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    spawn_flapjack_auto_port_process_with_env(data_dir, no_auth, &[], stdout, stderr)
}

fn spawn_flapjack_auto_port_process_with_env(
    data_dir: &str,
    no_auth: bool,
    extra_env: &[(&str, &str)],
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    spawn_flapjack_process_with_env(data_dir, no_auth, None, extra_env, stdout, stderr)
}

pub(crate) fn add_documents_batch_at(bind_addr: &str, index_name: &str, payload: Value) -> i64 {
    let path = format!("/1/indexes/{index_name}/batch");
    let response = http_json_request(bind_addr, "POST", &path, &payload);
    let status_ok = response.status == 200 || response.status == 202;
    assert!(
        status_ok,
        "batch write should succeed, got status {}, body: {}",
        response.status, response.body
    );

    extract_task_id_from_body(&response.body)
}

/// TODO: Document wait_for_task_published_at.
pub(crate) fn wait_for_task_published_at(
    bind_addr: &str,
    index_name: &str,
    task_id: i64,
    timeout: Duration,
) -> Value {
    let path = format!("/1/indexes/{index_name}/task/{task_id}");
    let started_at = Instant::now();
    let deadline = started_at + timeout;
    let mut last_body = Value::Null;

    loop {
        assert!(
            started_at.elapsed() <= timeout,
            "timed out waiting for task {task_id} to publish after {:?}, last body: {}",
            timeout,
            last_body
        );

        let response = match http_request_before_deadline(bind_addr, "GET", &path, None, deadline) {
            Ok(response) => response,
            // Crash/restart tests can briefly observe socket-level EAGAIN/timeout/refused
            // while the task-polling loop is still within its overall retry window.
            Err(error) if is_transient_http_transport_error(&error) => {
                last_body = serde_json::json!({ "transientTransportError": error });
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(error) => panic!("task polling request should succeed: {error}"),
        };
        assert_eq!(
            response.status, 200,
            "task polling should return HTTP 200, got {} for task {} with body {}",
            response.status, task_id, response.body
        );

        let body: Value = serde_json::from_str(&response.body).unwrap_or_else(|error| {
            panic!(
                "task response must be valid JSON for task {}: {} ({})",
                task_id, response.body, error
            )
        });
        match classify_task_poll_response(task_id, &body) {
            TaskPollOutcome::Published => return body,
            TaskPollOutcome::Pending => last_body = body,
            TaskPollOutcome::TerminalFailure(message) => {
                panic!("task {task_id} reached terminal failure state: {message}. body: {body}");
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// TODO: Document spawn_flapjack_process.
fn spawn_flapjack_process(
    data_dir: &str,
    no_auth: bool,
    bind_addr: Option<&str>,
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    spawn_flapjack_process_with_env(data_dir, no_auth, bind_addr, &[], stdout, stderr)
}

/// TODO: Document spawn_flapjack_process_with_env.
fn spawn_flapjack_process_with_env(
    data_dir: &str,
    no_auth: bool,
    bind_addr: Option<&str>,
    extra_env: &[(&str, &str)],
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    let mut command = flapjack_process_command();
    if no_auth {
        command.arg("--no-auth");
    }
    if let Some(bind_addr) = bind_addr {
        command.arg("--bind-addr").arg(bind_addr);
    } else {
        command.arg("--auto-port");
    }
    command
        .arg("--data-dir")
        .arg(data_dir)
        .envs(extra_env.iter().copied())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .expect("failed to spawn flapjack process")
}

fn allocate_ephemeral_bind_addr() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("failed to reserve local test port");
    let bind_addr = listener
        .local_addr()
        .expect("reserved local test port must expose an address");
    format!("127.0.0.1:{}", bind_addr.port())
}

fn wait_for_auto_port_ready_or_reap_child(
    child: &mut Child,
    startup_timeout: Duration,
    health_timeout: Duration,
) -> String {
    let startup_result = panic::catch_unwind(AssertUnwindSafe(|| {
        let bind_addr = wait_for_startup_bind_addr(child, startup_timeout);
        wait_for_health(&bind_addr, health_timeout);
        bind_addr
    }));

    match startup_result {
        Ok(bind_addr) => bind_addr,
        Err(payload) => {
            // Auto-port startup can panic before RunningServer owns the process;
            // reaping here keeps failed probes from leaking a server.
            kill_and_wait_child(child);
            panic::resume_unwind(payload);
        }
    }
}

fn kill_and_wait_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// TODO: Document wait_for_startup_bind_addr.
fn wait_for_startup_bind_addr(child: &mut Child, timeout: Duration) -> String {
    let stdout = child
        .stdout
        .take()
        .expect("child stdout should be piped for startup capture");
    let stderr = child
        .stderr
        .take()
        .expect("child stderr should be piped for startup capture");

    let (tx, rx) = mpsc::channel::<String>();
    spawn_pipe_reader(stdout, tx.clone());
    spawn_pipe_reader(stderr, tx);

    let start = Instant::now();
    let mut observed = Vec::new();
    loop {
        if let Some(status) = child
            .try_wait()
            .expect("failed checking flapjack child process status")
        {
            panic!(
                "flapjack exited before startup banner ({status}). output:\n{}",
                observed.join("\n")
            );
        }

        if start.elapsed() > timeout {
            panic!(
                "timed out waiting for startup banner after {:?}. output:\n{}",
                timeout,
                observed.join("\n")
            );
        }

        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                let clean = strip_ansi(&line);
                observed.push(clean.clone());
                if let Some(bind_addr) = extract_bind_addr_from_banner_line(&clean) {
                    return bind_addr;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!(
                    "startup output stream closed before bind address was observed. output:\n{}",
                    observed.join("\n")
                );
            }
        }
    }
}

/// TODO: Document spawn_pipe_reader.
fn spawn_pipe_reader<R: Read + Send + 'static>(reader: R, tx: mpsc::Sender<String>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    let _ = tx.send(trimmed);
                }
                Err(_) => break,
            }
        }
    });
}

fn extract_bind_addr_from_banner_line(line: &str) -> Option<String> {
    let marker = "http://127.0.0.1:";
    let start = line.find(marker)?;
    let candidate = &line[start + "http://".len()..];
    let end = candidate
        .find(char::is_whitespace)
        .unwrap_or(candidate.len());
    let bind_addr = candidate[..end].trim_end_matches('/');
    if bind_addr.starts_with("127.0.0.1:") {
        Some(bind_addr.to_string())
    } else {
        None
    }
}

/// TODO: Document wait_for_health.
fn wait_for_health(bind_addr: &str, timeout: Duration) {
    let start = Instant::now();
    let deadline = start + timeout;
    loop {
        if start.elapsed() > timeout {
            panic!(
                "timed out waiting for /health on {} after {:?}",
                bind_addr, timeout
            );
        }

        if let Ok(response) =
            http_request_before_deadline(bind_addr, "GET", "/health", None, deadline)
        {
            if response.status == 200 && response.body.contains("\"status\":\"ok\"") {
                return;
            }
        }

        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn http_request(
    bind_addr: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<HttpResponse, String> {
    http_request_with_headers(bind_addr, method, path, &[], body)
}

pub(crate) fn http_request_with_read_timeout(
    bind_addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    read_timeout: Duration,
) -> Result<HttpResponse, String> {
    http_request_with_headers_and_read_timeout(bind_addr, method, path, headers, body, read_timeout)
}

/// TODO: Document open_http_request_with_read_timeout.
pub(crate) fn open_http_request_with_read_timeout(
    bind_addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    read_timeout: Duration,
) -> Result<TcpStream, String> {
    let body = body.unwrap_or("");
    let mut stream = TcpStream::connect(bind_addr)
        .map_err(|e| format!("failed to connect to {}: {}", bind_addr, e))?;
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| format!("failed setting read timeout: {}", e))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("failed setting write timeout: {}", e))?;
    write_http_request(&mut stream, bind_addr, method, path, headers, body)?;
    Ok(stream)
}

fn persistent_idempotency_env(ttl: Duration) -> [(&'static str, &'static str); 2] {
    let ttl_secs = ttl.as_secs().max(1);
    let ttl = Box::leak(ttl_secs.to_string().into_boxed_str());
    [
        ("FLAPJACK_IDEMPOTENCY_PERSISTENT", "true"),
        ("FLAPJACK_IDEMPOTENCY_TTL_SECS", ttl),
    ]
}

fn http_json_request(bind_addr: &str, method: &str, path: &str, body: &Value) -> JsonResponse {
    let response = http_request_with_headers(bind_addr, method, path, &[], Some(&body.to_string()))
        .unwrap_or_else(|error| panic!("HTTP request should succeed for {method} {path}: {error}"));
    let parsed_body = serde_json::from_str::<Value>(&response.body).unwrap_or_else(|error| {
        panic!(
            "response body for {method} {path} must be valid JSON: {} ({error})",
            response.body
        )
    });

    JsonResponse {
        status: response.status,
        body: parsed_body,
    }
}

fn extract_task_id_from_body(body: &Value) -> i64 {
    body["taskID"]
        .as_i64()
        .or_else(|| body["taskID"].as_u64().map(|value| value as i64))
        .unwrap_or_else(|| panic!("batch response must include numeric taskID: {body}"))
}

/// TODO: Document classify_task_poll_response.
fn classify_task_poll_response(task_id: i64, body: &Value) -> TaskPollOutcome {
    let status = body["status"].as_str();
    let pending_task = body["pendingTask"].as_bool();

    if status == Some("published") && pending_task == Some(false) {
        return TaskPollOutcome::Published;
    }

    if status.is_none() || pending_task.is_none() {
        return TaskPollOutcome::TerminalFailure(format!(
            "task {task_id} returned malformed task payload: {body}"
        ));
    }

    let terminal_status = matches!(status, Some("failed" | "canceled" | "cancelled"));
    if terminal_status || (pending_task == Some(false) && status != Some("published")) {
        let error = body
            .get("error")
            .map(Value::to_string)
            .unwrap_or_else(|| "no error payload".to_string());
        return TaskPollOutcome::TerminalFailure(format!(
            "task {task_id} returned status {:?} with pendingTask {:?} and error {}",
            status, pending_task, error
        ));
    }

    TaskPollOutcome::Pending
}

fn is_transient_http_transport_error(error: &str) -> bool {
    error.contains("Resource temporarily unavailable")
        || error.contains("timed out")
        || error.contains("Connection refused")
        || error.contains("Connection reset")
}

struct JsonResponse {
    status: u16,
    body: Value,
}

/// Time budget for one HTTP request: the maximum duration of one socket read and
/// the wall-clock deadline shared by all attempts. Each attempt receives only
/// the time still remaining, so connection and write overhead cannot consume the
/// retry or make the request outlive a deadline owned by its caller.
#[derive(Clone, Debug)]
struct HttpRequestBudget {
    deadline: Option<Instant>,
    attempt_timeout: Duration,
    #[cfg(test)]
    transient_read_observer: Option<Arc<AtomicUsize>>,
}

impl HttpRequestBudget {
    fn new(deadline: Instant, attempt_timeout: Duration) -> Self {
        Self {
            deadline: Some(deadline),
            attempt_timeout: attempt_timeout.max(MIN_HTTP_READ_TIMEOUT),
            #[cfg(test)]
            transient_read_observer: None,
        }
    }

    /// Budget that may retry transient reads for `total`, using the default
    /// per-attempt read timeout.
    fn lasting(total: Duration) -> Self {
        Self::lasting_from(Instant::now(), total)
    }

    /// Budget for a caller that owns an overall `deadline`: never outlives that
    /// deadline, and never withholds control past the default request budget.
    fn until(deadline: Instant) -> Self {
        let now = Instant::now();
        let remaining = deadline
            .saturating_duration_since(now)
            .min(DEFAULT_HTTP_REQUEST_BUDGET);
        Self::lasting_from(now, remaining)
    }

    fn lasting_from(start: Instant, total: Duration) -> Self {
        Self::new(start + total, total.min(DEFAULT_HTTP_READ_TIMEOUT))
    }

    /// One attempt with an explicit socket read timeout and no retries, for
    /// callers whose assertion is about that timeout itself.
    fn single_attempt(read_timeout: Duration) -> Self {
        Self {
            deadline: None,
            attempt_timeout: read_timeout.max(MIN_HTTP_READ_TIMEOUT),
            #[cfg(test)]
            transient_read_observer: None,
        }
    }

    #[cfg(test)]
    fn with_transient_read_observer(mut self, observer: Arc<AtomicUsize>) -> Self {
        self.transient_read_observer = Some(observer);
        self
    }

    fn attempt_timeout(&self) -> Duration {
        self.attempt_timeout
    }

    fn initial_attempt_timeout(&self) -> Option<Duration> {
        match self.deadline {
            Some(_) => self.remaining_attempt_timeout(),
            None => Some(self.attempt_timeout),
        }
    }

    fn retry_attempt_timeout(&self) -> Option<Duration> {
        self.deadline.and_then(|_| self.remaining_attempt_timeout())
    }

    fn remaining_attempt_timeout(&self) -> Option<Duration> {
        let remaining = self
            .deadline
            .expect("remaining timeout requires a request deadline")
            .saturating_duration_since(Instant::now());
        (remaining >= MIN_HTTP_READ_TIMEOUT).then(|| remaining.min(self.attempt_timeout))
    }

    #[cfg(test)]
    fn record_transient_read_retry(&self) {
        if let Some(observer) = &self.transient_read_observer {
            observer.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[cfg(not(test))]
    fn record_transient_read_retry(&self) {}
}

/// TODO: Document http_request_with_headers.
pub(crate) fn http_request_with_headers(
    bind_addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<HttpResponse, String> {
    http_request_with_headers_and_budget(
        bind_addr,
        method,
        path,
        headers,
        body,
        HttpRequestBudget::lasting(DEFAULT_HTTP_REQUEST_BUDGET),
    )
}

/// Issue a request on behalf of a loop that owns `deadline`, so transient-read
/// retries can never push past the timeout that loop is enforcing.
fn http_request_before_deadline(
    bind_addr: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    deadline: Instant,
) -> Result<HttpResponse, String> {
    http_request_with_headers_and_budget(
        bind_addr,
        method,
        path,
        &[],
        body,
        HttpRequestBudget::until(deadline),
    )
}

/// TODO: Document http_request_with_headers_and_read_timeout.
fn http_request_with_headers_and_read_timeout(
    bind_addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    read_timeout: Duration,
) -> Result<HttpResponse, String> {
    http_request_with_headers_and_budget(
        bind_addr,
        method,
        path,
        headers,
        Some(body.unwrap_or("")),
        HttpRequestBudget::single_attempt(read_timeout),
    )
}

fn http_request_with_headers_and_budget(
    bind_addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    budget: HttpRequestBudget,
) -> Result<HttpResponse, String> {
    let mut stream = open_http_request_with_read_timeout(
        bind_addr,
        method,
        path,
        headers,
        body,
        budget.attempt_timeout(),
    )?;
    read_http_response(&mut stream, bind_addr, budget)
}

fn read_http_response(
    stream: &mut impl HttpResponseReader,
    bind_addr: &str,
    budget: HttpRequestBudget,
) -> Result<HttpResponse, String> {
    let mut raw = Vec::new();
    let mut next_attempt_timeout = budget.initial_attempt_timeout();
    let mut last_read_error = None;
    loop {
        let Some(attempt_timeout) = next_attempt_timeout else {
            return Err(last_read_error.unwrap_or_else(|| {
                format!("failed reading response from {bind_addr}: request budget exhausted")
            }));
        };
        stream
            .set_response_read_timeout(attempt_timeout)
            .map_err(|error| format!("failed setting read timeout: {error}"))?;
        match stream.read_to_end(&mut raw) {
            Ok(_) => break,
            Err(error) => {
                let message = format!("failed reading response from {bind_addr}: {error}");
                if !is_transient_http_transport_error(&message) {
                    return Err(message);
                }
                budget.record_transient_read_retry();
                last_read_error = Some(message);
                next_attempt_timeout = budget.retry_attempt_timeout();
            }
        }
    }

    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("invalid HTTP response from {}: {}", bind_addr, text))?;
    let status_line = head
        .lines()
        .next()
        .ok_or_else(|| format!("missing HTTP status line from {}: {}", bind_addr, head))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("missing HTTP status code in line: {}", status_line))?
        .parse::<u16>()
        .map_err(|e| format!("invalid HTTP status in '{}': {}", status_line, e))?;
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();

    Ok(HttpResponse {
        status,
        headers,
        body: payload.to_string(),
    })
}

trait HttpResponseReader: Read {
    fn set_response_read_timeout(&self, timeout: Duration) -> std::io::Result<()>;
}

impl HttpResponseReader for TcpStream {
    fn set_response_read_timeout(&self, timeout: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(timeout))
    }
}

/// TODO: Document write_http_request.
fn write_http_request(
    stream: &mut TcpStream,
    bind_addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(), String> {
    let mut request = format!(
        "{method} {path} HTTP/1.0\r\nHost: {bind_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (header_name, header_value) in headers {
        request.push_str(header_name);
        request.push_str(": ");
        request.push_str(header_value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);

    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("failed writing request to {}: {}", bind_addr, e))
}

pub(crate) fn admin_auth_headers(api_key: &str) -> [(&'static str, &str); 2] {
    [
        ("x-algolia-application-id", "test-app"),
        ("x-algolia-api-key", api_key),
    ]
}

pub(crate) fn extract_key_from_banner(stdout: &str) -> String {
    for line in stdout.lines() {
        if let Some(position) = line.find("Admin API Key:") {
            let after = &line[position + "Admin API Key:".len()..];
            let cleaned = strip_ansi(after);
            let key = cleaned.trim();
            if !key.is_empty() {
                return key.to_string();
            }
        }
    }
    panic!("Could not extract key from banner:\n{}", stdout);
}

pub(crate) fn extract_admin_key_hash_from_json(json_str: &str) -> String {
    let data: serde_json::Value = serde_json::from_str(json_str).expect("valid JSON");
    data["keys"]
        .as_array()
        .expect("keys array")
        .iter()
        .find(|entry| entry["description"] == "Admin API Key")
        .expect("admin key entry")["hash"]
        .as_str()
        .expect("hash field")
        .to_string()
}

pub(crate) fn admin_entry_exists_in_json(json_str: &str) -> bool {
    let Ok(data) = serde_json::from_str::<serde_json::Value>(json_str) else {
        return false;
    };
    data["keys"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .any(|entry| entry["description"] == "Admin API Key")
        })
        .unwrap_or(false)
}

/// TODO: Document strip_ansi.
fn strip_ansi(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\x1b' {
            while let Some(&next) = chars.peek() {
                chars.next();
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            result.push(character);
        }
    }
    result
}
