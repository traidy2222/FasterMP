"""Tests for tools/test_build_publish.py: python3 tools/test_test_build_publish.py"""

import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_build_publish as t  # noqa: E402

REPO = "owner/FasterMP"
SHA = "a" * 40
NEW = "b" * 40


def pr(number=7, sha=SHA, labels=("test-build",), state="open", fork=False, body=None, title="Faster cars"):
    return {
        "number": number, "state": state, "title": title, "body": body,
        "labels": [{"name": n} for n in labels],
        "head": {"sha": sha, "repo": {"full_name": "someone/FasterMP" if fork else REPO}},
        "base": {"ref": "main", "sha": "c" * 40},
    }


class Deciding(unittest.TestCase):
    def test_the_label_put_on_publishes_the_head_and_approves_it(self):
        got = t.decide("pull_request_target", {"action": "labeled", "label": {"name": "test-build"}, "pull_request": pr()})
        self.assertEqual(got, {"do": "publish", "pr": 7, "sha": SHA, "approve": True})

    def test_other_labels_and_actions_do_nothing(self):
        for payload in [{"action": "labeled", "label": {"name": "bug"}, "pull_request": pr()},
                        {"action": "unlabeled", "label": {"name": "bug"}, "pull_request": pr()},
                        {"action": "synchronize", "pull_request": pr()}]:
            self.assertEqual(t.decide("pull_request_target", payload)["do"], "skip", payload)
        closed = {"action": "labeled", "label": {"name": "test-build"}, "pull_request": pr(state="closed")}
        self.assertEqual(t.decide("pull_request_target", closed)["do"], "skip")

    def test_the_label_taken_off_or_closing_removes(self):
        off = {"action": "unlabeled", "label": {"name": "test-build"}, "pull_request": pr()}
        self.assertEqual(t.decide("pull_request_target", off), {"do": "remove", "pr": 7})
        self.assertEqual(t.decide("pull_request_target", {"action": "closed", "pull_request": pr()}), {"do": "remove", "pr": 7})

    def test_a_finished_build_is_looked_up_only_when_it_passed(self):
        run = {"event": "pull_request", "conclusion": "success", "head_sha": SHA, "id": 5, "pull_requests": [{"number": 7}]}
        self.assertEqual(t.decide("workflow_run", {"workflow_run": run}), {"do": "find", "sha": SHA, "run": 5, "prs": [7]})
        for change in [{"conclusion": "failure"}, {"conclusion": "cancelled"}, {"event": "push"}]:
            self.assertEqual(t.decide("workflow_run", {"workflow_run": {**run, **change}})["do"], "skip", change)
        self.assertEqual(t.decide("push", {})["do"], "skip")


class Publishing(unittest.TestCase):
    def test_this_repositorys_pull_request_publishes_every_head_while_labelled(self):
        self.assertIsNone(t.may_publish(pr(), SHA, None, REPO))
        self.assertIsNone(t.may_publish(pr(sha=NEW), NEW, SHA, REPO))

    def test_a_forks_only_the_head_that_was_approved(self):
        self.assertIsNone(t.may_publish(pr(fork=True), SHA, SHA, REPO))
        self.assertIn("fork", t.may_publish(pr(fork=True, sha=NEW), NEW, SHA, REPO))
        self.assertIn("fork", t.may_publish(pr(fork=True), SHA, None, REPO))

    def test_nothing_without_the_label_open_and_at_its_head(self):
        self.assertIn("label", t.may_publish(pr(labels=()), SHA, SHA, REPO))
        self.assertIn("closed", t.may_publish(pr(state="closed"), SHA, SHA, REPO))
        self.assertIn("head", t.may_publish(pr(sha=NEW), SHA, SHA, REPO))

    def test_the_approved_commit_reads_back_from_the_comment(self):
        body = t.comment(REPO, 7, SHA, SHA, "Published")
        self.assertEqual(t.approved_in(body), SHA)
        self.assertIsNone(t.approved_in(t.comment(REPO, 7, None, None, "Removed")))
        self.assertIsNone(t.approved_in(None))
        self.assertIn(t.download_url(REPO, 7), body)

    def test_the_fluxer_post_is_kept_in_the_notes(self):
        notes = t.notes(REPO, pr(), SHA, "123456")
        self.assertEqual(t.fluxer_in(notes), "123456")
        self.assertIsNone(t.fluxer_in(t.notes(REPO, pr(), SHA, None)))


class Text(unittest.TestCase):
    BODY = "## What this changes\nCars.\n\n## What to test\n<!-- say what -->\n- Drive a car\n- Crash it\n\n## How it was checked\n- [x] tests"

    def test_what_to_test_is_its_section_alone(self):
        self.assertEqual(t.what_to_test(self.BODY), "- Drive a car\n- Crash it")
        self.assertEqual(t.what_to_test(self.BODY.replace("## What to test", "### what to test?")), "- Drive a car\n- Crash it")
        self.assertEqual(t.what_to_test("no sections"), "")
        self.assertEqual(t.what_to_test(None), "")
        self.assertEqual(t.what_to_test("## What to test\r\nJoin\r\n## Next\r\nx"), "Join")

    def test_a_public_post_mentions_nobody_and_fits(self):
        text = t.quiet("@everyone look <@123> <@&9> <#5> @here", 100)
        self.assertNotIn("@everyone", text)
        self.assertNotIn("@here", text)
        self.assertNotIn("<@", text)
        self.assertNotIn("<#", text)
        self.assertEqual(len(t.quiet("x" * 500, 100)), 100)
        post = t.fluxer_post(REPO, pr(body=self.BODY, title="@everyone hi"), SHA)
        self.assertEqual(post["allowed_mentions"], {"parse": []})
        self.assertNotIn("@everyone", post["embeds"][0]["title"])
        self.assertIn("Drive a car", post["embeds"][0]["description"])


class Zip(unittest.TestCase):
    def make(self, names, build=f"pull request #7\nCommit {SHA}"):
        d = tempfile.mkdtemp()
        p = Path(d) / "b.zip"
        with zipfile.ZipFile(p, "w") as z:
            for n in names:
                z.writestr(n, build if n == "build.txt" else "x")
        return p

    def test_a_test_builds_zip_passes(self):
        t.check_zip(self.make(t.FILES), 7, SHA)

    def test_anything_else_is_refused(self):
        with self.assertRaises(ValueError):
            t.check_zip(self.make(t.FILES | {"extra.exe"}), 7, SHA)
        with self.assertRaises(ValueError):
            t.check_zip(self.make(t.FILES - {"README.txt"}), 7, SHA)
        with self.assertRaises(ValueError):
            t.check_zip(self.make({f"dir/{n}" for n in t.FILES}), 7, SHA)
        with self.assertRaises(ValueError):
            t.check_zip(self.make(t.FILES), 8, SHA)
        with self.assertRaises(ValueError):
            t.check_zip(self.make(t.FILES), 7, NEW)


if __name__ == "__main__":
    unittest.main()
