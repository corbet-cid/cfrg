"""Unit tests for wiki-watch (stdlib only, no network).

    python3 -m unittest -v test_wiki_watch
"""

import importlib.machinery
import importlib.util
import json
import os
import stat
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Example settings; read when the module loads.
os.environ.update({
    "WIKI_WATCH_API": "https://git.example.org/api/v1",
    "WIKI_WATCH_HOSTS": "git.example.org forge.example.org",
    "WIKI_WATCH_ORGS": "cmtymeet corbet-libre corbet-fsl",
    "WIKI_WATCH_IDENTITIES": "Pat Owner, owner@example.org",
})
_loader = importlib.machinery.SourceFileLoader("wiki_watch", str(HERE / "wiki-watch"))
_spec = importlib.util.spec_from_loader("wiki_watch", _loader)
ww = importlib.util.module_from_spec(_spec)
_loader.exec_module(ww)

US = {"name": "Pat Owner", "email": "owner@example.org"}
THEM = {"name": "Alex Example", "email": "alex@example.org"}


def commit(sha, who, date="2020-10-23T12:00:00Z"):
    return {"sha": sha, "author": dict(who, date=date), "message": "m"}


class FakeClient:
    """Serves canned API answers and counts requests."""

    def __init__(self, routes):
        self.routes = routes
        self.calls = []
        self.requests = 0

    def get(self, path, params=None):
        self.calls.append((path, dict(params or {})))
        self.requests += 1
        key = (path, (params or {}).get("page"))
        if key in self.routes:
            return self.routes[key]
        if (path, None) in self.routes:
            return self.routes[(path, None)]
        return 404, 0, None


def page_meta(name, sha, who=US, date="2020-10-23T12:00:00Z"):
    return {"title": name, "sub_url": name, "last_commit": {"sha": sha, "author": dict(who, date=date)}}


class Identity(unittest.TestCase):
    def test_own_by_name_and_email_case_insensitive(self):
        ours = ww.our_identities()
        self.assertTrue(ww.is_own(commit("a", US), ours))
        self.assertTrue(ww.is_own({"author": {"name": "x", "email": US["email"].upper()}}, ours))
        self.assertFalse(ww.is_own(commit("a", THEM), ours))
        self.assertFalse(ww.is_own({}, ours))

    def test_extra_identities(self):
        ours = ww.our_identities(["Alex Example"])
        self.assertTrue(ww.is_own(commit("a", THEM), ours))
        os.environ["WIKI_WATCH_OURS"] = "alex@example.org, other"
        try:
            self.assertTrue(ww.is_own(commit("a", THEM), ww.our_identities()))
        finally:
            del os.environ["WIKI_WATCH_OURS"]


class Stops(unittest.TestCase):
    ours = ww.our_identities()

    def test_stops_at_baseline_and_grandfathers_it(self):
        commits = [commit("n2", THEM), commit("n1", THEM), commit("old", THEM), commit("older", THEM)]
        foreign, stop = ww.foreign_until_stop(commits, self.ours, "old")
        self.assertEqual([c["sha"] for c in foreign], ["n2", "n1"])
        self.assertEqual(stop, "baseline")

    def test_stops_at_own_commit(self):
        commits = [commit("n1", THEM), commit("mine", US), commit("x", THEM)]
        foreign, stop = ww.foreign_until_stop(commits, self.ours, "zzz")
        self.assertEqual([c["sha"] for c in foreign], ["n1"])
        self.assertEqual(stop, "own")

    def test_baseline_before_own_wins(self):
        commits = [commit("n1", THEM), commit("base", THEM), commit("mine", US)]
        foreign, stop = ww.foreign_until_stop(commits, self.ours, "base")
        self.assertEqual((len(foreign), stop), (1, "baseline"))

    def test_no_stop_lists_everything(self):
        foreign, stop = ww.foreign_until_stop([commit("a", THEM), commit("b", THEM)], self.ours, None)
        self.assertEqual((len(foreign), stop), (2, None))

    def test_empty(self):
        self.assertEqual(ww.foreign_until_stop([], self.ours, "x"), ([], None))


class Pagination(unittest.TestCase):
    ours = ww.our_identities()

    def test_second_history_page_only_when_no_stop(self):
        rev = "/repos/o/r/wiki/revisions/Home"
        routes = {
            (rev, 1): (200, 4, {"commits": [commit("a", THEM), commit("b", THEM)]}),
            (rev, 2): (200, 4, {"commits": [commit("c", THEM), commit("base", THEM)]}),
        }
        client = FakeClient(routes)
        rows, stop = ww.page_foreign(client, "o/r", "Home", self.ours, "base")
        self.assertEqual([r["commit"] for r in rows], ["a", "b", "c"])
        self.assertEqual(stop, "baseline")
        self.assertEqual(client.requests, 2)

    def test_first_page_stop_makes_one_request(self):
        rev = "/repos/o/r/wiki/revisions/Home"
        client = FakeClient({(rev, 1): (200, 90, {"commits": [commit("a", THEM), commit("base", THEM)]})})
        rows, stop = ww.page_foreign(client, "o/r", "Home", self.ours, "base")
        self.assertEqual((len(rows), stop, client.requests), (1, "baseline", 1))

    def test_page_name_is_quoted(self):
        client = FakeClient({})
        ww.page_foreign(client, "o/r", "A b/c", self.ours, None)
        self.assertEqual(client.calls[0][0], "/repos/o/r/wiki/revisions/A%20b%2Fc")

    def test_missing_total_stops_on_empty(self):
        rev = "/repos/o/r/wiki/revisions/Home"
        client = FakeClient({(rev, 1): (200, 0, {"commits": [commit("a", THEM)]}),
                             (rev, 2): (200, 0, {"commits": []})})
        rows, stop = ww.page_foreign(client, "o/r", "Home", self.ours, None)
        self.assertEqual((len(rows), stop, client.requests), (1, None, 2))


class Baseline(unittest.TestCase):
    def test_wiki_state_head_is_newest_page_commit(self):
        pages = [{"page": "A", "sha": "s1", "date": "2020-10-23T10:00:00Z"},
                 {"page": "B", "sha": "s2", "date": "2020-10-23T12:00:00Z"},
                 {"page": "C", "sha": "s3", "date": "2020-10-22T09:00:00Z"}]
        state = ww.wiki_state(pages)
        self.assertEqual(state["head"], "s2")
        self.assertEqual(state["pages"], {"A": "s1", "B": "s2", "C": "s3"})
        self.assertEqual(ww.wiki_state([])["head"], None)

    def test_org_wikis_and_take_baseline(self):
        repo = lambda n, contents, ext=None: {"name": n, "has_wiki": True,
                                              "has_wiki_contents": contents, "external_wiki": ext}
        routes = {
            ("/orgs/corbet-libre/repos", None): (200, 3, [repo("cpsd", True), repo("cbcn", False),
                                                          repo("ext", True, {"x": 1})]),
            ("/orgs/cmtymeet/repos", None): (200, 1, [repo("cmeet", False)]),
            ("/orgs/corbet-fsl/repos", None): (200, 0, []),
            ("/repos/corbet-libre/cpsd/wiki/pages", None): (200, 2, [page_meta("Home", "h1"),
                                                                      page_meta("Security", "s1")]),
        }
        data = ww.take_baseline(FakeClient(routes), ww.ORGS, "2020-10-23T13:00:00Z")
        self.assertEqual(list(data["wikis"]), ["corbet-libre/cpsd"])
        self.assertEqual(data["wikis"]["corbet-libre/cpsd"]["pages"], {"Home": "h1", "Security": "s1"})
        self.assertEqual(data["taken_at"], "2020-10-23T13:00:00Z")
        self.assertEqual(data["orgs"], list(ww.ORGS))

    def test_probe_when_server_lacks_contents_flag(self):
        routes = {
            ("/orgs/o/repos", None): (200, 2, [{"name": "a", "has_wiki": True},
                                                {"name": "b", "has_wiki": True}]),
            ("/repos/o/a/wiki/pages", None): (200, 1, [page_meta("Home", "h")]),
        }
        self.assertEqual(ww.org_wikis(FakeClient(routes), "o"), ["o/a"])

    def test_org_repo_pagination(self):
        r = lambda n: {"name": n, "has_wiki_contents": True}
        routes = {("/orgs/o/repos", 1): (200, 3, [r("a"), r("b")]),
                  ("/orgs/o/repos", 2): (200, 3, [r("c")])}
        client = FakeClient(routes)
        self.assertEqual(ww.org_wikis(client, "o"), ["o/a", "o/b", "o/c"])
        self.assertEqual(client.requests, 2)

    def test_save_refuses_overwrite_without_force_and_is_atomic(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "sub" / "baseline.json"
            ww.save_baseline(path, {"wikis": {}, "taken_at": "t"})
            self.assertTrue(path.exists())
            self.assertEqual([p.name for p in path.parent.iterdir()], ["baseline.json"])
            with self.assertRaises(ww.WatchError):
                ww.save_baseline(path, {"wikis": {}, "taken_at": "u"})
            self.assertEqual(json.loads(path.read_text())["taken_at"], "t")
            ww.save_baseline(path, {"wikis": {}, "taken_at": "u"}, force=True)
            self.assertEqual(json.loads(path.read_text())["taken_at"], "u")

    def test_load_missing_and_malformed(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ww.WatchError) as ctx:
                ww.load_baseline(Path(tmp) / "none.json")
            self.assertIn("wiki-watch baseline", str(ctx.exception))
            bad = Path(tmp) / "bad.json"
            bad.write_text("[]")
            with self.assertRaises(ww.WatchError):
                ww.load_baseline(bad)


class Watch(unittest.TestCase):
    ours = ww.our_identities()
    base = {"taken_at": "2020-10-23T13:00:00Z",
            "wikis": {"o/r": {"head": "h", "pages": {"Home": "base-home", "Security": "base-sec"}}}}

    def routes(self):
        return {
            ("/repos/o/r/wiki/pages", None): (200, 3, [page_meta("Home", "n1", THEM),
                                                        page_meta("Security", "base-sec", THEM),
                                                        page_meta("Fresh", "f1", THEM)]),
            ("/repos/o/r/wiki/revisions/Home", None): (200, 3, {"commits": [
                commit("n1", THEM, "2020-10-24T08:00:00Z"), commit("base-home", US), commit("o", THEM)]}),
            ("/repos/o/r/wiki/revisions/Security", None): (200, 2, {"commits": [
                commit("base-sec", THEM), commit("old", THEM)]}),
            ("/repos/o/r/wiki/revisions/Fresh", None): (200, 1, {"commits": [
                commit("f1", THEM, "2020-10-24T09:00:00Z")]}),
        }

    def test_only_commits_after_baseline_and_existing_content_never_listed(self):
        rows, summary = ww.watch(FakeClient(self.routes()), ["o/r"], self.ours, self.base)
        self.assertEqual([(r["page"], r["commit"], r["note"]) for r in rows],
                         [("Fresh", "f1", "new page"), ("Home", "n1", "")])
        self.assertEqual((summary["wikis"], summary["pages"], summary["skipped"]), (1, 3, []))

    def test_wiki_without_wiki_is_skipped(self):
        rows, summary = ww.watch(FakeClient({}), ["o/none"], self.ours, self.base)
        self.assertEqual((rows, summary["skipped"], summary["wikis"]), ([], ["o/none"], 0))

    def test_wiki_missing_from_baseline_is_new(self):
        routes = {("/repos/n/w/wiki/pages", None): (200, 1, [page_meta("Home", "x", THEM)]),
                  ("/repos/n/w/wiki/revisions/Home", None): (200, 1, {"commits": [commit("x", THEM)]})}
        rows, _ = ww.watch(FakeClient(routes), ["n/w"], self.ours, self.base)
        self.assertEqual([(r["commit"], r["note"]) for r in rows], [("x", "new wiki")])

    def test_baseline_commit_gone_flags_the_page(self):
        routes = {("/repos/o/r/wiki/pages", None): (200, 1, [page_meta("Home", "x", THEM)]),
                  ("/repos/o/r/wiki/revisions/Home", None): (200, 1, {"commits": [commit("x", THEM)]})}
        rows, _ = ww.watch(FakeClient(routes), ["o/r"], self.ours, self.base)
        self.assertEqual([r["note"] for r in rows], ["baseline commit not found"])

    def test_nothing_new_is_empty(self):
        routes = {("/repos/o/r/wiki/pages", None): (200, 1, [page_meta("Home", "base-home", THEM)]),
                  ("/repos/o/r/wiki/revisions/Home", None): (200, 1, {"commits": [commit("base-home", THEM)]})}
        rows, _ = ww.watch(FakeClient(routes), ["o/r"], self.ours, self.base)
        self.assertEqual(rows, [])


class Presentation(unittest.TestCase):
    def test_clean_strips_controls_and_bounds_length(self):
        self.assertEqual(ww.clean("a\x1b[31m\nb‮c", 40), "a?[31m b?c")
        self.assertEqual(len(ww.clean("x" * 100, 10)), 10)
        self.assertTrue(ww.clean("x" * 100, 10).endswith("~"))

    def test_render_table_and_empty(self):
        rows = [{"wiki": "o/r", "page": "Home", "author": "Alex", "date": "2020-10-24T08:00:00Z",
                 "commit": "abcdef1234567890", "note": "new page"}]
        out = ww.render(rows, {"wikis": 1, "pages": 2, "skipped": ["o/x"]}, 3, "2020-10-23T13:00:00Z")
        self.assertIn("2020-10-24 08:00", out)
        self.assertIn("abcdef12", out)
        self.assertNotIn("abcdef123", out)
        self.assertIn("1 foreign commit(s) after baseline 2020-10-23T13:00:00Z", out)
        self.assertIn("No wiki: o/x", out)
        empty = ww.render([], {"wikis": 1, "pages": 2, "skipped": []}, 3, "t")
        self.assertIn("No foreign commits after the baseline.", empty)


class Pacing(unittest.TestCase):
    def test_throttle_spaces_calls_one_second_apart(self):
        now = [100.0]
        slept = []

        def sleep(seconds):
            slept.append(seconds)
            now[0] += seconds

        throttle = ww.Throttle(1.0, clock=lambda: now[0], sleep=sleep)
        throttle.wait()          # first call never waits
        now[0] += 0.25
        throttle.wait()          # 0.75 s still owed
        throttle.wait()          # a full second owed
        now[0] += 5
        throttle.wait()          # idle long enough: no sleep
        self.assertEqual(len(slept), 2)
        self.assertAlmostEqual(slept[0], 0.75)
        self.assertAlmostEqual(slept[1], 1.0)

    def test_redirect_to_foreign_host_is_refused(self):
        handler = ww.PacedRedirects(ww.Throttle(0))
        with self.assertRaises(ww.WatchError):
            handler.redirect_request(None, None, 302, "Found", {}, "https://evil.example/api/v1/x")
        with self.assertRaises(ww.WatchError):
            handler.redirect_request(None, None, 302, "Found", {}, "http://forge.example.org/api/v1/x")

    def test_client_refuses_foreign_base(self):
        with self.assertRaises(ww.WatchError):
            ww.Client("tok", "https://example.org/api/v1")


class Credential(unittest.TestCase):
    def helper(self, tmp, body):
        path = Path(tmp) / "helper"
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(path.stat().st_mode | stat.S_IXUSR)
        return path

    def test_token_parsed(self):
        with tempfile.TemporaryDirectory() as tmp:
            helper = self.helper(tmp, "cat >/dev/null\nprintf 'username=u\\npassword=sekrit\\n'\n")
            self.assertEqual(ww.fetch_token(helper), "sekrit")

    def test_failure_message_never_contains_helper_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            helper = self.helper(tmp, "echo password=sekrit >&2\nexit 3\n")
            with self.assertRaises(ww.WatchError) as ctx:
                ww.fetch_token(helper)
            self.assertNotIn("sekrit", str(ctx.exception))
            self.assertIn("exit 3", str(ctx.exception))

    def test_no_token_is_an_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            helper = self.helper(tmp, "cat >/dev/null\nprintf 'username=u\\n'\n")
            with self.assertRaises(ww.WatchError):
                ww.fetch_token(helper)


class Config(unittest.TestCase):
    def test_wiki_list_comments_and_duplicates(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "wikis.txt"
            path.write_text("# c\ncorbet-libre/cpsd  # inline\n\ncorbet-libre/cpsd\no/r\n")
            self.assertEqual(ww.read_wiki_list(path), ["corbet-libre/cpsd", "o/r"])

    def test_validate_wikis(self):
        self.assertEqual(ww.validate_wikis(["o/r"]), ["o/r"])
        for bad in ("o", "o/r/x", "../x", "o/r?x=1", "o/ r"):
            with self.assertRaises(ww.WatchError):
                ww.validate_wikis([bad])


if __name__ == "__main__":
    unittest.main()
