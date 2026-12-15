"""Read exact-run jobs, preserving release proof during a Jobs API outage.

Only a first attempt has an unambiguous complete check suite. Reruns retain
the attempt-specific Jobs API requirement; no commit-wide check lookup is used.
"""
import argparse
import json
import re
import subprocess
import sys


class EvidenceError(ValueError):
    pass


class APIError(Exception):
    def __init__(self, stderr):
        super().__init__("GitHub metadata request failed")
        match = re.search(r"\bHTTP\s+(\d{3})\b", stderr or "")
        self.status = int(match[1]) if match else None


def api(path):
    try:
        value = subprocess.check_output(
            ["gh", "api", "--hostname", "github.com", "--method", "GET",
             "--paginate", "--slurp", path], stderr=subprocess.PIPE, text=True, timeout=30)
    except subprocess.CalledProcessError as error:
        raise APIError(error.stderr) from error
    pages = json.loads(value)
    if not isinstance(pages, list) or not pages or any(not isinstance(p, dict) for p in pages):
        raise EvidenceError("invalid API pages")
    return pages


def _run(repository, run_id, source, conclusion, attempt, branch):
    pages = api(f"repos/{repository}/actions/runs/{run_id}")
    if len(pages) != 1:
        raise EvidenceError("invalid run response")
    run = pages[0]
    if (type(run.get("id")) is not int or run["id"] != run_id
            or run.get("head_sha") != source or run.get("event") != "push"
            or run.get("status") != "completed" or run.get("conclusion") != conclusion
            or type(run.get("run_attempt")) is not int or run["run_attempt"] != 1
            or (attempt is not None and run["run_attempt"] != attempt)
            or (branch is not None and run.get("head_branch") != branch)
            or type(run.get("check_suite_id")) is not int or run["check_suite_id"] < 1):
        raise EvidenceError("run identity or first-attempt terminal state differs")
    return run


def read_jobs(repository, run_id, source, *, conclusion, attempt=None, branch=None):
    if (not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository)
            or type(run_id) is not int or run_id < 1
            or not re.fullmatch(r"[0-9a-f]{40}", source)
            or conclusion not in ("success", "failure")
            or (attempt is not None and (type(attempt) is not int or attempt < 1))):
        raise EvidenceError("invalid run coordinates")
    suffix = f"/attempts/{attempt}" if attempt is not None else ""
    try:
        pages = api(f"repos/{repository}/actions/runs/{run_id}{suffix}/jobs?per_page=100")
    except APIError as error:
        if error.status is None or not 500 <= error.status < 600 or attempt not in (None, 1):
            raise EvidenceError("job metadata unavailable") from error
    else:
        if any(not isinstance(page.get("jobs"), list) for page in pages):
            raise EvidenceError("invalid jobs response")
        jobs = [job for page in pages for job in page["jobs"]]
        if any(not isinstance(job, dict) or not isinstance(job.get("name"), str)
               or not isinstance(job.get("status"), str)
               or (job.get("conclusion") is not None and not isinstance(job["conclusion"], str))
               for job in jobs):
            raise EvidenceError("invalid job")
        return jobs

    before = _run(repository, run_id, source, conclusion, attempt, branch)
    suite_id = before["check_suite_id"]
    pages = api(f"repos/{repository}/check-suites/{suite_id}/check-runs?filter=all&per_page=100")
    if any(type(page.get("total_count")) is not int
           or not isinstance(page.get("check_runs"), list) for page in pages):
        raise EvidenceError("invalid suite response")
    checks = [check for page in pages for check in page["check_runs"]]
    if not checks or any(page["total_count"] != len(checks) for page in pages):
        raise EvidenceError("incomplete suite response")
    ids, job_ids, jobs = set(), set(), []
    location = re.compile(rf"https://github\.com/{re.escape(repository)}/actions/runs/{run_id}/job/([1-9][0-9]*)")
    for check in checks:
        if not isinstance(check, dict):
            raise EvidenceError("invalid check")
        match = location.fullmatch(check.get("details_url", ""))
        name = check.get("name")
        if (type(check.get("id")) is not int or check["id"] < 1 or check["id"] in ids
                or check.get("head_sha") != source
                or not isinstance(check.get("check_suite"), dict)
                or type(check["check_suite"].get("id")) is not int
                or check["check_suite"]["id"] != suite_id
                or not isinstance(check.get("app"), dict) or check["app"].get("slug") != "github-actions"
                or check.get("status") != "completed" or not isinstance(check.get("conclusion"), str)
                or not check["conclusion"] or not isinstance(name, str) or not name
                or any(ord(c) < 32 or ord(c) == 127 for c in name)
                or match is None or match[1] in job_ids):
            raise EvidenceError("check does not prove this exact run")
        ids.add(check["id"])
        job_ids.add(match[1])
        jobs.append({"id": int(match[1]), "name": name, "status": check["status"],
                     "conclusion": check["conclusion"]})
    after = _run(repository, run_id, source, conclusion, attempt, branch)
    if after["check_suite_id"] != suite_id:
        raise EvidenceError("run suite changed during verification")
    return jobs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repository")
    parser.add_argument("run_id", type=int)
    parser.add_argument("source")
    parser.add_argument("--conclusion", choices=("success", "failure"), required=True)
    parser.add_argument("--failed-names", action="store_true")
    parser.add_argument("--require-successful-job")
    args = parser.parse_args()
    try:
        jobs = read_jobs(args.repository, args.run_id, args.source, conclusion=args.conclusion)
        if args.require_successful_job:
            required=[job for job in jobs if job['name']==args.require_successful_job]
            if len(required)!=1 or required[0].get('status')!='completed' or required[0].get('conclusion')!='success':
                print('required fenced first hop did not succeed; failure acknowledgement refused',file=sys.stderr)
                return 3
        if args.failed_names:
            for job in jobs:
                if job.get("conclusion") == "failure":
                    print(job["name"])
        else:
            print(json.dumps(jobs))
    except (APIError, ValueError, TypeError, KeyError, OSError, subprocess.SubprocessError):
        print("release job evidence could not be verified", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
