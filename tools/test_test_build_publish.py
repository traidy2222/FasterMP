"""Tests for tools/test_build_publish.py: python3 tools/test_test_build_publish.py"""

import sys
import tempfile
import unittest
import warnings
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


def run(**change):
    r = {"id": 5, "run_number": 1, "path": t.WORKFLOW_PATH, "event": "pull_request", "conclusion": "success",
         "head_sha": SHA, "head_repository": {"full_name": REPO}, "repository": {"full_name": REPO},
         "pull_requests": [{"number": 7}]}
    r.update(change)
    return r


class Resolving(unittest.TestCase):
    def test_the_label_put_on_names_the_pull_request_and_approves_its_head(self):
        got = t.resolve("pull_request_target", {"action": "labeled", "label": {"name": "test-build"}, "pull_request": pr()})
        self.assertEqual(got, {"pr": 7, "approve": SHA})

    def test_label_off_and_closing_name_it_without_approving(self):
        for payload in [{"action": "unlabeled", "label": {"name": "test-build"}, "pull_request": pr()},
                        {"action": "closed", "pull_request": pr(state="closed")},
                        {"action": "labeled", "label": {"name": "test-build"}, "pull_request": pr(state="closed")}]:
            self.assertEqual(t.resolve("pull_request_target", payload), {"pr": 7, "approve": None}, payload)

    def test_other_labels_and_actions_are_skipped(self):
        for payload in [{"action": "labeled", "label": {"name": "bug"}, "pull_request": pr()},
                        {"action": "unlabeled", "label": {"name": "bug"}, "pull_request": pr()},
                        {"action": "synchronize", "pull_request": pr()}]:
            self.assertIn("skip", t.resolve("pull_request_target", payload), payload)
        self.assertIn("skip", t.resolve("push", {}))

    def test_a_passed_test_run_names_its_pull_request_or_its_commit(self):
        self.assertEqual(t.resolve("workflow_run", {"workflow_run": run()}), {"pr": 7, "approve": None})
        fork = run(pull_requests=[], head_repository={"full_name": "someone/FasterMP"})
        self.assertEqual(t.resolve("workflow_run", {"workflow_run": fork}), {"sha": SHA, "head_repo": "someone/FasterMP"})
        for change in [{"conclusion": "failure"}, {"event": "push"}, {"path": ".github/workflows/other.yml"}]:
            self.assertIn("skip", t.resolve("workflow_run", {"workflow_run": run(**change)}), change)


class Deciding(unittest.TestCase):
    def test_labelled_open_and_built_publishes(self):
        self.assertEqual(t.desired(pr(), None, REPO, 5)[0], "publish")
        self.assertEqual(t.desired(pr(fork=True), SHA, REPO, 5)[0], "publish")

    def test_label_off_or_closed_removes_whatever_the_event(self):
        self.assertEqual(t.desired(pr(labels=()), SHA, REPO, 5)[0], "remove")
        self.assertEqual(t.desired(pr(state="closed"), SHA, REPO, 5)[0], "remove")

    def test_a_forks_new_commit_or_an_unfinished_build_keeps_what_is_there(self):
        self.assertEqual(t.desired(pr(fork=True, sha=NEW), SHA, REPO, 5)[0], "keep")
        self.assertEqual(t.desired(pr(fork=True), None, REPO, 5)[0], "keep")
        self.assertEqual(t.desired(pr(), None, REPO, None)[0], "keep")

    def test_checked_again_right_before_a_change(self):
        self.assertIsNone(t.still(pr(), SHA, None, REPO))
        self.assertIn("label", t.still(pr(labels=()), SHA, None, REPO))
        self.assertIn("closed", t.still(pr(state="closed"), SHA, None, REPO))
        self.assertIn("moved on", t.still(pr(sha=NEW), SHA, None, REPO))
        self.assertIn("fork", t.still(pr(fork=True, sha=NEW), NEW, SHA, REPO))

    def test_the_build_is_the_passed_test_run_of_that_exact_commit_and_repository(self):
        self.assertEqual(t.pick_run([run()], pr(), REPO), 5)
        self.assertEqual(t.pick_run([run(id=5, run_number=1), run(id=6, run_number=2)], pr(), REPO), 6)
        for change in [{"head_sha": NEW}, {"conclusion": "failure"}, {"path": ".github/workflows/x.yml"},
                       {"event": "pull_request_target"}, {"head_repository": {"full_name": "someone/FasterMP"}},
                       {"repository": {"full_name": "someone/FasterMP"}}]:
            self.assertIsNone(t.pick_run([run(**change)], pr(), REPO), change)
        self.assertEqual(t.pick_run([run(head_repository={"full_name": "someone/FasterMP"})], pr(fork=True), REPO), 5)

    def test_the_approved_commit_reads_back_from_the_comment(self):
        body = t.comment(REPO, 7, SHA, SHA, "Published")
        self.assertEqual(t.approved_in(body), SHA)
        self.assertIsNone(t.approved_in(t.comment(REPO, 7, None, None, "Removed")))
        self.assertIsNone(t.approved_in(None))
        self.assertIn(t.download_url(REPO, 7), body)

    def test_the_notes_keep_what_was_published_and_the_fluxer_post(self):
        notes = t.notes(REPO, pr(), "123456")
        self.assertEqual(t.fluxer_in(notes), "123456")
        self.assertEqual(t.published_in(notes), SHA)
        self.assertIsNone(t.fluxer_in(t.notes(REPO, pr(), None)))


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
        for bad in ["@everyone", "@here", "<@", "<#"]:
            self.assertNotIn(bad, text)
        self.assertEqual(len(t.quiet("x" * 500, 100)), 100)
        post = t.fluxer_post(REPO, pr(body=self.BODY, title="@everyone hi"))
        self.assertEqual(post["allowed_mentions"], {"parse": []})
        self.assertNotIn("@everyone", post["embeds"][0]["title"])
        self.assertIn("Drive a car", post["embeds"][0]["description"])


class Zip(unittest.TestCase):
    BUILD = f"FasterMP test build\r\npr=7\r\nhead={SHA}\r\nbase=main\r\n"

    def make(self, entries=None, build=BUILD, sizes=None):
        p = Path(tempfile.mkdtemp()) / "b.zip"
        with zipfile.ZipFile(p, "w") as z, warnings.catch_warnings():
            warnings.simplefilter("ignore")  # a duplicate name on purpose
            for n in entries if entries is not None else t.FILES:
                z.writestr(n, build if n == "build.txt" else "x" * (sizes or {}).get(n, 1))
        return p

    def test_a_test_builds_zip_gives_its_programs(self):
        got = t.check_zip(self.make(), pr())
        self.assertEqual(sorted(got), sorted(t.PROGRAMS))

    def test_names_must_be_exact_once_each_and_plain(self):
        for entries in [list(t.FILES) + ["extra.exe"], [n for n in t.FILES if n != "README.txt"],
                        [f"dir/{n}" for n in t.FILES], list(t.FILES) + ["sixm.dll"]]:
            with self.assertRaises(ValueError, msg=entries):
                t.check_zip(self.make(entries), pr())
        p = Path(tempfile.mkdtemp()) / "link.zip"
        with zipfile.ZipFile(p, "w") as z:
            for n in t.FILES:
                info = zipfile.ZipInfo(n)
                if n == "sixm.dll":
                    info.external_attr = 0o120777 << 16  # a symbolic link
                z.writestr(info, self.BUILD if n == "build.txt" else "x")
        with self.assertRaises(ValueError):
            t.check_zip(p, pr())

    def test_sizes_are_bounded_unpacked(self):
        with self.assertRaises(ValueError):
            t.check_zip(self.make(sizes={"README.txt": t.FILES["README.txt"] + 1}), pr())
        with self.assertRaises(ValueError):
            t.check_zip(self.make(build="pr=7\n" + "x" * t.FILES["build.txt"]), pr())

    def test_build_txt_must_name_exactly_this_pull_request_commit_and_base(self):
        for build in [self.BUILD.replace("pr=7", "pr=8"), self.BUILD.replace("pr=7", "pr=77"),
                      self.BUILD.replace(SHA, NEW), self.BUILD.replace("base=main", "base=other"),
                      f"#7 {SHA} main", self.BUILD + "pr=8\r\n"]:
            with self.assertRaises(ValueError, msg=build):
                t.check_zip(self.make(build=build), pr())

    def test_testers_get_the_default_branchs_installer_and_a_fresh_build_txt(self):
        trusted = Path(tempfile.mkdtemp())
        (trusted / "README.txt").write_text("trusted readme")
        (trusted / "test-install.bat").write_text("trusted bat")
        out = Path(tempfile.mkdtemp()) / "out.zip"
        t.tester_zip(out, {"sixm.dll": b"d", "sixm_host.dll": b"h", "sixm-server.exe": b"s"}, t.build_txt(REPO, pr(), 5), trusted)
        with zipfile.ZipFile(out) as z:
            self.assertEqual(sorted(z.namelist()), sorted(t.FILES))
            self.assertEqual(z.read("test-install.bat"), b"trusted bat")
            fields = t.build_fields(z.read("build.txt").decode())
        self.assertEqual(fields, {"pr": "7", "head": SHA, "base": "main", "run": "5"})
        # What it builds passes its own check.
        t.check_zip(out, pr())


if __name__ == "__main__":
    unittest.main()
