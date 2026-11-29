"""Find successful trusted candidate CI for the release target's exact Git tree."""
import json
import re
import subprocess
import sys


SHA = re.compile(r"[0-9a-f]{40}\Z")


def github_json(*args):
    return json.loads(subprocess.check_output(["gh", *args], stderr=subprocess.DEVNULL, timeout=60))


def successful_candidate(repository, target_sha, workflow, *, gh=github_json):
    if repository != "flapjackhq/flapjack" or workflow != "ci.yml" or not SHA.fullmatch(target_sha):
        return None
    try:
        # A bounded recent-run lookup keeps the release preflight within its
        # existing five-minute budget. Exact-SHA success remains unrestricted.
        runs = gh("run", "list", "--repo", repository, "--workflow", workflow,
                  "--event", "push", "--status", "success", "--limit", "100",
                  "--json", "databaseId,headSha,headBranch,event,status,conclusion")
        if not isinstance(runs, list):
            return None
        candidates = [run for run in runs if isinstance(run, dict)
                      and type(run.get("databaseId")) is int and run["databaseId"] > 0
                      and run.get("event") == "push" and run.get("status") == "completed"
                      and run.get("conclusion") == "success"
                      and isinstance(run.get("headBranch"), str)
                      and run["headBranch"].startswith("public-candidate/")
                      and len(run["headBranch"]) > len("public-candidate/")
                      and isinstance(run.get("headSha"), str) and SHA.fullmatch(run["headSha"])]
        if not candidates:
            return None
        target_tree = gh("api", f"repos/{repository}/git/commits/{target_sha}")["tree"]["sha"]
        if not isinstance(target_tree, str) or not SHA.fullmatch(target_tree):
            return None
        # Resolve candidate commit/tree pairs in one read, rather than making
        # a separate network request for every historical candidate.
        objects = " ".join(
            f'c{i}: object(oid: "{run["headSha"]}") {{ ... on Commit {{ oid tree {{ oid }} }} }}'
            for i, run in enumerate(candidates)
        )
        query = 'query { repository(owner: "flapjackhq", name: "flapjack") { ' + objects + ' } }'
        response = gh("api", "graphql", "-f", "query=" + query)
        if response.get("errors"):
            return None
        commits = response["data"]["repository"]
        for i, run in enumerate(candidates):
            commit = commits.get(f"c{i}")
            if (isinstance(commit, dict) and commit.get("oid") == run["headSha"]
                    and isinstance(commit.get("tree"), dict)
                    and commit["tree"].get("oid") == target_tree):
                return run["databaseId"], run["headSha"], target_tree
    except (subprocess.SubprocessError, OSError, ValueError, KeyError, TypeError, AttributeError):
        # An unreadable or incomplete proof never creates a new release path.
        return None
    return None


if __name__ == "__main__":
    match = successful_candidate(*sys.argv[1:])
    if match is None:
        sys.exit(3)
    run_id, head_sha, tree = match
    print(f"candidate push CI run {run_id} is terminal success for identical tree {tree} ({head_sha})")
