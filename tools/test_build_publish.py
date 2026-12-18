#!/usr/bin/env python3
"""Publishes a pull request's test build (.github/workflows/test-build.yml).

The `test` workflow builds every pull request and keeps the zip as the artifact
`test-build` (see `tools/test-build/`). Nothing is handed to testers until a
maintainer puts the `test-build` label on the pull request. Then this:

- makes or updates the pre-release `test-pr-<N>` (never "latest", so no updater,
  launcher or website takes it) with the zip as `FasterMP-test-pr<N>.zip`, a link
  that needs no GitHub sign-in and stays the same for the pull request's life;
- says so in one comment on the pull request, edited in place;
- posts once to Fluxer's test-builds channel (`FLUXER_WEBHOOK`, optional), and
  edits that post when a newer commit is published.

New commits of a pull request from this repository are published by themselves
while the label stays on. From a fork, only the commit that was the head when the
label went on: a newer one needs the label taken off and put on again. Removing
the label or closing the pull request deletes the pre-release and its tag.

It runs from the default branch and never runs code from the pull request: the
artifact is checked to be the zip it should be and passed on unopened otherwise.
Everything it reads from the pull request (title, body) is treated as text.

  python3 tools/test_build_publish.py        # in the workflow (GITHUB_* set)
  python3 tools/test_test_build_publish.py
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path

LABEL = "test-build"
WORKFLOW = "test.yml"
ARTIFACT = "test-build"
MARK = "<!-- fastermp-test-build"
# The files a test build's zip holds, at its top.
FILES = {"sixm.dll", "sixm_host.dll", "sixm-server.exe", "README.txt", "test-install.bat", "build.txt"}
MOST_BYTES = 256 * 1024 * 1024
PURPLE = 9133302
# Whose comment holds the approval. The pull request's author can't edit it. Another login only to
# try this script by hand.
BOT = os.environ.get("TEST_BUILD_BOT") or "github-actions[bot]"


def tag(pr: int) -> str:
    return f"test-pr-{pr}"


def asset(pr: int) -> str:
    return f"FasterMP-test-pr{pr}.zip"


def download_url(repo: str, pr: int) -> str:
    return f"https://github.com/{repo}/releases/download/{tag(pr)}/{asset(pr)}"


# ---- deciding ---------------------------------------------------------------


def decide(event: str, payload: dict) -> dict:
    """What an event asks for, from the payload alone: `publish` (`pr`, `sha`, and `run` when
    a finished build is named), `remove` (`pr`), `find` (a finished build whose pull request
    must be looked up by `sha`), or `skip` (`why`)."""
    if event == "pull_request_target":
        action = payload.get("action")
        pr = payload.get("pull_request") or {}
        n = pr.get("number")
        label = (payload.get("label") or {}).get("name")
        if action == "labeled" and label == LABEL:
            if pr.get("state") != "open":
                return {"do": "skip", "why": "closed"}
            return {"do": "publish", "pr": n, "sha": pr["head"]["sha"], "approve": True}
        if action == "unlabeled" and label == LABEL:
            return {"do": "remove", "pr": n}
        if action == "closed":
            return {"do": "remove", "pr": n}
        return {"do": "skip", "why": f"{action} {label}"}
    if event == "workflow_run":
        run = payload.get("workflow_run") or {}
        if run.get("event") != "pull_request":
            return {"do": "skip", "why": "not a pull request's build"}
        if run.get("conclusion") != "success":
            return {"do": "skip", "why": f"build {run.get('conclusion')}"}
        return {"do": "find", "sha": run["head_sha"], "run": run["id"],
                "prs": [p["number"] for p in run.get("pull_requests") or []]}
    return {"do": "skip", "why": f"event {event}"}


def may_publish(pr: dict, sha: str, approved: str | None, repo: str) -> str | None:
    """Why `sha` of pull request `pr` must not be published now, or None when it may."""
    if pr.get("state") != "open":
        return "the pull request is closed"
    if LABEL not in {label["name"] for label in pr.get("labels", [])}:
        return f"no `{LABEL}` label"
    if pr["head"]["sha"] != sha:
        return "not the pull request's head any more"
    fork = (pr["head"].get("repo") or {}).get("full_name") != repo
    if fork and approved != sha:
        return "a fork's new commit: take the label off and put it on again to publish it"
    return None


def what_to_test(body: str | None) -> str:
    """The pull request's "What to test" section, as written (no heading), or ""."""
    lines = (body or "").replace("\r\n", "\n").split("\n")
    out, inside = [], False
    for line in lines:
        heading = re.match(r"^\s{0,3}#{1,6}\s+(.*?)\s*#*\s*$", line)
        if heading:
            if inside:
                break
            inside = re.fullmatch(r"what to test\??:?", heading.group(1).strip(), re.I) is not None
            continue
        if inside:
            out.append(line)
    text = re.sub(r"<!--.*?-->", "", "\n".join(out), flags=re.S).strip()
    return text


def quiet(text: str, most: int) -> str:
    """`text` for a public channel: no mentions of anyone, at most `most` characters."""
    text = re.sub(r"<(@[!&]?|#)\d+>", "", text)
    text = text.replace("@", "@\u200b")
    return text if len(text) <= most else text[: most - 1].rstrip() + "…"


def approved_in(comment: str | None) -> str | None:
    m = re.search(MARK + r" approved=([0-9a-f]{40}) -->", comment or "")
    return m.group(1) if m else None


def fluxer_in(notes: str | None) -> str | None:
    m = re.search(r"<!-- fluxer=(\d{1,25}) -->", notes or "")
    return m.group(1) if m else None


def check_zip(path: Path, pr: int, sha: str) -> None:
    """Raises unless `path` is a test build's zip of pull request `pr` at `sha`."""
    if path.stat().st_size > MOST_BYTES:
        raise ValueError("the zip is too large")
    with zipfile.ZipFile(path) as z:
        names = set(z.namelist())
        if names != FILES:
            raise ValueError(f"the zip holds {sorted(names)}, not {sorted(FILES)}")
        build = z.read("build.txt").decode("utf-8", "replace")
    if f"#{pr}" not in build or sha not in build:
        raise ValueError("build.txt names another pull request or commit")


def notes(repo: str, pr: dict, sha: str, fluxer: str | None) -> str:
    n = pr["number"]
    test = what_to_test(pr.get("body"))
    fork = (pr["head"].get("repo") or {}).get("full_name") != repo
    return "\n".join([
        f"**Test build of [#{n}](https://github.com/{repo}/pull/{n}): {quiet(pr['title'], 200)}**",
        "",
        f"Commit `{sha[:7]}`, merged onto `{pr['base']['ref']}` for this build. Not a release: "
        "it never updates itself, and nothing takes it as one.",
        "",
        f"**Download:** [{asset(n)}]({download_url(repo, n)}): extract it, close the game, run "
        "`test-install.bat`. `test-install.bat undo` puts the release back. "
        "[Tester guide](https://github.com/" + repo + "/blob/main/docs/players/test-builds.md)",
        "",
        "**What to test**",
        "",
        quiet(test, 3000) if test else "_The pull request doesn't say: see its description._",
        "",
        ("New commits on this fork's pull request are published only when the label is put on again."
         if fork else "Updated by itself with each new commit while the `test-build` label is on."),
        "",
        f"<!-- fluxer={fluxer} -->" if fluxer else "",
    ]).rstrip() + "\n"


def comment(repo: str, n: int, sha: str | None, approved: str | None, said: str) -> str:
    mark = f"{MARK} approved={approved} -->" if approved else f"{MARK} -->"
    lines = [mark, "### 🧪 Test build", "", said]
    if sha:
        lines += ["", f"**[{asset(n)}]({download_url(repo, n)})** (commit `{sha[:7]}`): extract it, "
                  "close the game, run `test-install.bat`; `test-install.bat undo` goes back to the release. "
                  f"[Tester guide](https://github.com/{repo}/blob/main/docs/players/test-builds.md)"]
    return "\n".join(lines) + "\n"


def fluxer_post(repo: str, pr: dict, sha: str) -> dict:
    n = pr["number"]
    test = what_to_test(pr.get("body"))
    return {
        "content": f"🧪 New test build: pull request #{n}. Download: <{download_url(repo, n)}>",
        "embeds": [{
            "title": quiet(f"🧪 #{n}: {pr['title']}", 240),
            "url": f"https://github.com/{repo}/pull/{n}",
            "color": PURPLE,
            "description": quiet(test, 3500) if test else "The pull request doesn't say what to test: see its description.",
            "fields": [
                {"name": "⬇️ Download", "value": f"[{asset(n)}]({download_url(repo, n)})", "inline": False},
                {"name": "Commit", "value": f"`{sha[:7]}`", "inline": True},
                {"name": "Install", "value": "Close the game, run `test-install.bat`. Undo: `test-install.bat undo`", "inline": True},
            ],
        }],
        "allowed_mentions": {"parse": []},
    }


# ---- doing ------------------------------------------------------------------


def gh(*args: str, input: str | None = None, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(["gh", *args], input=input, text=True, capture_output=True, check=check)


def api(path: str, *args: str) -> object:
    return json.loads(gh("api", path, *args).stdout or "null")


def bot_comment(repo: str, n: int) -> dict | None:
    for page in json.loads(gh("api", "--paginate", "--slurp", f"repos/{repo}/issues/{n}/comments").stdout):
        for c in page:
            if (c.get("user") or {}).get("login") == BOT and MARK in (c.get("body") or ""):
                return c
    return None


def say(repo: str, n: int, body: str) -> None:
    old = bot_comment(repo, n)
    if old:
        gh("api", "-X", "PATCH", f"repos/{repo}/issues/comments/{old['id']}", "-f", f"body={body}")
    else:
        gh("api", f"repos/{repo}/issues/{n}/comments", "-f", f"body={body}")


def build_run(repo: str, sha: str) -> int | None:
    runs = api(f"repos/{repo}/actions/workflows/{WORKFLOW}/runs?head_sha={sha}&event=pull_request&status=success&per_page=5")
    found = [r["id"] for r in runs.get("workflow_runs", [])]
    return found[0] if found else None


def release_notes(repo: str, n: int) -> str | None:
    r = gh("release", "view", tag(n), "--repo", repo, "--json", "body", check=False)
    return json.loads(r.stdout)["body"] if r.returncode == 0 else None


def to_fluxer(url: str, payload: dict, message: str | None) -> str | None:
    """Posts (or edits `message`); the post's id, or None when Fluxer refused."""
    target = f"{url}/messages/{message}" if message else f"{url}?wait=true"
    req = urllib.request.Request(target, data=json.dumps(payload).encode(), method="PATCH" if message else "POST",
                                 headers={"Content-Type": "application/json", "User-Agent": "fastermp-test-builds"})
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            got = json.loads(r.read() or b"{}")
        return str(got.get("id") or message or "") or None
    except Exception as e:  # The URL holds the webhook's key: never print it.
        print(f"fluxer: {type(e).__name__} {getattr(e, 'code', '')}".rstrip())
        return message


def publish(repo: str, pr: dict, sha: str, run: int, approved: str | None) -> None:
    n = pr["number"]
    with tempfile.TemporaryDirectory() as d:
        gh("run", "download", str(run), "--repo", repo, "--name", ARTIFACT, "--dir", d)
        zips = list(Path(d).glob("*.zip"))
        if len(zips) != 1 or len(list(Path(d).iterdir())) != 1:
            raise ValueError("the artifact should hold one zip")
        check_zip(zips[0], n, sha)
        named = Path(d) / asset(n)
        zips[0].rename(named)
        old = release_notes(repo, n)
        flux = fluxer_in(old)
        url = os.environ.get("FLUXER_WEBHOOK", "").strip()
        if url:
            flux = to_fluxer(url, fluxer_post(repo, pr, sha), flux)
        text = Path(d) / "notes.md"
        text.write_text(notes(repo, pr, sha, flux), encoding="utf-8")
        if old is None:
            target = sha if (pr["head"].get("repo") or {}).get("full_name") == repo else pr["base"]["sha"]
            gh("release", "create", tag(n), str(named), "--repo", repo, "--prerelease", "--latest=false",
               "--target", target, "--title", f"Test build: PR #{n}", "--notes-file", str(text))
        else:
            gh("release", "upload", tag(n), str(named), "--repo", repo, "--clobber")
            gh("release", "edit", tag(n), "--repo", repo, "--prerelease", "--latest=false", "--notes-file", str(text))
    say(repo, n, comment(repo, n, sha, approved, "Published: testers can download it with no GitHub sign-in."))
    print(f"published {tag(n)} at {sha[:7]}")


def remove(repo: str, n: int) -> None:
    if release_notes(repo, n) is None:
        print(f"no {tag(n)}")
        return
    gh("release", "delete", tag(n), "--repo", repo, "--cleanup-tag", "--yes")
    if bot_comment(repo, n):
        say(repo, n, comment(repo, n, None, None, "Removed: the label came off or the pull request closed. "
                             "Put the `test-build` label on again to publish."))
    print(f"removed {tag(n)}")


def main() -> int:
    repo = os.environ["GITHUB_REPOSITORY"]
    event = os.environ["GITHUB_EVENT_NAME"]
    payload = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    what = decide(event, payload)
    if what["do"] == "skip":
        print(f"skip: {what['why']}")
        return 0
    if what["do"] == "remove":
        remove(repo, what["pr"])
        return 0
    if what["do"] == "find":
        numbers = what["prs"] or [p["number"] for p in api(f"repos/{repo}/pulls?state=open&per_page=100")
                                  if p["head"]["sha"] == what["sha"]]
        if not numbers:
            print("skip: no open pull request at this commit")
            return 0
        what = {"do": "publish", "pr": numbers[0], "sha": what["sha"], "run": what["run"], "approve": False}
    pr = api(f"repos/{repo}/pulls/{what['pr']}")
    n, sha = pr["number"], what["sha"]
    old = bot_comment(repo, n)
    approved = sha if what["approve"] else approved_in(old and old.get("body"))
    why = may_publish(pr, sha, approved, repo)
    if why:
        print(f"skip: {why}")
        if what["approve"] is False and old and "fork" in why:
            say(repo, n, comment(repo, n, None, approved, f"Commit `{sha[:7]}` isn't published: {why}."))
        return 0
    run = what.get("run") or build_run(repo, sha)
    if run is None:
        say(repo, n, comment(repo, n, None, approved, f"Commit `{sha[:7]}` is approved for testing. Its build "
                             "isn't finished yet: it is published here when the `test` checks pass."))
        print("waiting for the build")
        return 0
    publish(repo, pr, sha, run, approved)
    return 0


if __name__ == "__main__":
    sys.exit(main())
