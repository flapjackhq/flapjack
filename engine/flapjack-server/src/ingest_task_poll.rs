//! Reconcile admitted tasks without repeating a write over a newer client value.
use super::*;

impl HttpSink<'_> {
    /// Success requires publication and a present integer-zero rejection count.
    /// Missing/invalid counts are uncertain, including answers from old engines.
    /// False permits resend only after the current writer's
    /// indexed task route returns 404. Three bounded reads otherwise end unknown.
    pub(super) fn poll_admitted_task(
        &self,
        task_id: i64,
        report: &mut IngestReport,
    ) -> Result<bool, SendError> {
        let path = format!(
            "{}/1/indexes/{}/task/{task_id}",
            self.endpoint.base_path.trim_end_matches('/'),
            self.index
        );
        for attempt in 0..RETRY_ATTEMPT_LIMIT {
            if attempt != 0 {
                std::thread::sleep(MAX_RETRY_AFTER_DELAY);
            }
            report.task_polls += 1;
            if let Ok(response) = self.exchange("GET", &path, "", "") {
                if let Some((status, body)) = task_reply(&response) {
                    if status == 404 {
                        return Ok(false);
                    }
                    let rejected = body.get("rejectedCount").and_then(Value::as_u64);
                    if let Some(count) = rejected.filter(|count| status == 200 && *count > 0) {
                        return Err(permanent_send_error(format!(
                            "admitted task {task_id} was not fully applied: {} rejected records",
                            count
                        )));
                    }
                    if status == 200
                        && body["status"] == "published"
                        && body["pendingTask"] == false
                        && rejected == Some(0)
                    {
                        return Ok(true);
                    }
                    if status == 400 && body["code"] == "task_failed" {
                        return Err(permanent_send_error(format!(
                            "admitted task {task_id} failed"
                        )));
                    }
                }
            }
        }
        Err(SendError {
            kind: SendErrorKind::Unknown,
            message: format!("write outcome unknown: task {task_id} not proven successful after bounded polling; no resend"),
        })
    }
}

fn task_reply(response: &[u8]) -> Option<(u16, Value)> {
    let text = std::str::from_utf8(response).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((status, serde_json::from_str(body).ok()?))
}
