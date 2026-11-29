"""Cancel push CI belonging to closed or superseded trusted public candidates."""
import json
import os
import subprocess
from urllib.parse import urlencode


def github_json(*args):
    raw = subprocess.check_output(["gh", *args], stderr=subprocess.DEVNULL, timeout=60)
    return json.loads(raw) if raw.strip() else None


def cancel_closed_candidate(repository, number, *, gh=github_json):
    if repository != "flapjackhq/flapjack" or type(number) is not int or number <= 0:
        return []
    prefix = f"repos/{repository}"
    pull = gh("api", f"{prefix}/pulls/{number}")
    head = pull.get("head") or {}
    branch = head.get("ref", "")
    if (pull.get("state") != "closed" or (head.get("repo") or {}).get("full_name") != repository
            or not branch.startswith("public-candidate/") or branch == "public-candidate/"):
        return []
    # A branch can be reused after a PR closes. Do not stop a new open PR's CI.
    query = urlencode({"state": "open", "head": f"flapjackhq:{branch}", "per_page": 100})
    if gh("api", f"{prefix}/pulls?{query}"):
        return []
    return cancel_branch_runs(repository, branch, gh=gh)


def cancel_superseded_candidates(repository, number, *, gh=github_json):
    if repository != "flapjackhq/flapjack" or type(number) is not int or number <= 0:
        return []
    prefix = f"repos/{repository}"

    def trusted_candidate(pull):
        head = pull.get("head") or {}
        branch = head.get("ref", "")
        return (pull.get("state") == "open" and type(pull.get("number")) is int
                and pull["number"] > 0 and (pull.get("base") or {}).get("ref") == "main"
                and (head.get("repo") or {}).get("full_name") == repository
                and branch.startswith("public-candidate/") and branch != "public-candidate/")

    current = gh("api", f"{prefix}/pulls/{number}")
    if not trusted_candidate(current) or current.get("draft", True):
        return []
    query = urlencode({"state": "open", "base": "main", "per_page": 100})
    pages = gh("api", "--paginate", "--slurp", f"{prefix}/pulls?{query}")
    candidates = [pull for page in pages for pull in page if trusted_candidate(pull)]
    # PR numbers order publication. A delayed old event must never stop newer CI.
    if (not any(pull["number"] == number for pull in candidates)
            or any(pull["number"] > number and not pull.get("draft", True) for pull in candidates)):
        return []
    branches = sorted({pull["head"]["ref"] for pull in candidates
                       if pull["number"] < number and pull["head"]["ref"] != current["head"]["ref"]})
    return [run for branch in branches for run in cancel_branch_runs(repository, branch, gh=gh)]


def cancel_branch_runs(repository, branch, *, gh=github_json):
    prefix = f"repos/{repository}"
    query = urlencode({"branch": branch, "event": "push", "per_page": 100})
    pages = gh("api", "--paginate", "--slurp", f"{prefix}/actions/workflows/ci.yml/runs?{query}")
    cancelled = []
    for page in pages:
        for run in page["workflow_runs"]:
            if (run.get("head_branch") != branch or run.get("event") != "push"
                    or (run.get("head_repository") or {}).get("full_name") != repository
                    or run.get("status") not in {"queued", "in_progress", "requested", "waiting", "pending"}
                    or type(run.get("id")) is not int or run["id"] <= 0):
                continue
            run_id = run["id"]
            try:
                gh("api", "--method", "POST", f"{prefix}/actions/runs/{run_id}/cancel")
            except subprocess.CalledProcessError:
                # Completion between listing and cancelling is a benign race;
                # permission failures or still-running work must remain visible.
                current = gh("api", f"{prefix}/actions/runs/{run_id}")
                if current.get("status") != "completed":
                    raise
            else:
                cancelled.append(run_id)
    return cancelled


if __name__ == "__main__":
    action = os.environ["PR_ACTION"]
    handler = {"closed": cancel_closed_candidate, "opened": cancel_superseded_candidates,
               "ready_for_review": cancel_superseded_candidates}[action]
    runs = handler(os.environ["GITHUB_REPOSITORY"], int(os.environ["PR_NUMBER"]))
    print("Cancelled obsolete-candidate CI runs:", runs)
