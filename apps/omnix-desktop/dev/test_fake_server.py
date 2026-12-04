"""Guards the replay then follow seam that ui/js/app.js's dedupe fix depends
on: `selectSession` reads the session log once with GET /sessions/:id, then
opens /sessions/:id/events and skips that many items off the stream, because
subscribing seeds the stream with the same log before it starts following new
items. That only works if the stream really does hand back exactly the items
GET already returned, in order, before anything new appears; this test says
so, against the real fake_server.py, not a description of it.

Run: python dev/test_fake_server.py
No new dependency: stdlib only (unittest, http.client, subprocess).
"""
import http.client
import json
import subprocess
import sys
import time
import unittest
from pathlib import Path

PORT = 31499
TOKEN = "devtoken"
SESSION_ID = "ses_dev0001"
HERE = Path(__file__).resolve().parent


class ReplayThenFollowTest(unittest.TestCase):
    server = None

    @classmethod
    def setUpClass(cls):
        cls.server = subprocess.Popen(
            [sys.executable, str(HERE / "fake_server.py"), str(PORT)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 5
        while time.time() < deadline:
            try:
                conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=1)
                conn.request("GET", "/health")
                conn.getresponse().read()
                conn.close()
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("fake_server.py did not come up")

    @classmethod
    def tearDownClass(cls):
        cls.server.terminate()
        cls.server.wait(timeout=5)

    def _get_log(self):
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        conn.request(
            "GET", f"/sessions/{SESSION_ID}", headers={"Authorization": f"Bearer {TOKEN}"}
        )
        resp = conn.getresponse()
        body = json.loads(resp.read())
        conn.close()
        return body

    def _read_stream_items(self, count):
        """Opens the event stream fresh and reads exactly `count` items off
        it plus one more, the way `selectSession` reads its log first and
        then skips that many items off the (re)opened stream."""
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        conn.request(
            "GET",
            f"/sessions/{SESSION_ID}/events",
            headers={"Authorization": f"Bearer {TOKEN}"},
        )
        resp = conn.getresponse()
        items = []
        buffer = ""
        while len(items) < count + 1:
            chunk = resp.fp.readline().decode()
            if not chunk:
                break
            buffer += chunk
            if buffer.endswith("\n\n"):
                items.append(_parse_frame(buffer))
                buffer = ""
        conn.close()
        return items

    def test_stream_replays_exactly_the_log_before_it_follows(self):
        log_before = self._get_log()
        stream_items = self._read_stream_items(len(log_before))

        replayed = stream_items[: len(log_before)]
        self.assertEqual(
            [item["item"] for item in replayed],
            [item["item"] for item in log_before],
            "the stream's replay portion must match GET /sessions/:id item "
            "for item, in order, or a client that skips len(log_before) "
            "items off the stream will drop or double a real one",
        )

        first_followed = stream_items[len(log_before)]
        self.assertNotIn(
            first_followed["item"],
            [item["item"] for item in log_before if item["item"] != "route"],
            "the first item after the replay boundary should be a genuinely "
            "new one from the canned turn, not a repeat of the log",
        )

    def test_a_blocked_prompt_logs_a_hook_message_and_turn_done_but_no_user_item(self):
        headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        conn.request("POST", "/sessions", body=json.dumps({"capability": "work"}), headers=headers)
        sid = json.loads(conn.getresponse().read())["id"]
        conn.request(
            "POST", f"/sessions/{sid}/turns", body=json.dumps({"text": "/blocked hi"}), headers=headers
        )
        self.assertEqual(conn.getresponse().status, 202)
        conn.request("GET", f"/sessions/{sid}", headers=headers)
        log = json.loads(conn.getresponse().read())
        conn.close()
        tail = [(i["item"], i["data"]) for i in log if i["item"] not in ("header", "session")]
        self.assertEqual([kind for kind, _ in tail], ["error", "turn.done"])
        self.assertTrue(tail[0][1]["hook"])
        self.assertEqual(tail[1][1]["stop"]["reason"], "blocked")

    def test_two_first_subscribers_start_one_canned_turn_with_stamped_calls(self):
        """Two streams opened at once on a fresh session start its canned
        turn once, and each of its tool items carries a millisecond `ts`, as
        the real server stamps them, so a replay reads real elapsed times."""
        import threading

        headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        conn.request("POST", "/sessions", body=json.dumps({"capability": "work"}), headers=headers)
        sid = json.loads(conn.getresponse().read())["id"]
        conn.close()
        streams = []

        def subscribe():
            c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
            c.request("GET", f"/sessions/{sid}/events", headers=headers)
            c.getresponse()
            streams.append(c)

        openers = [threading.Thread(target=subscribe) for _ in range(2)]
        for t in openers:
            t.start()
        for t in openers:
            t.join()
        deadline = time.time() + 15
        log = []
        while time.time() < deadline:
            c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
            c.request("GET", f"/sessions/{sid}", headers=headers)
            log = json.loads(c.getresponse().read())
            c.close()
            if any(i["item"] == "approval.needed" for i in log):
                break
            time.sleep(0.2)
        for c in streams:
            c.close()
        self.assertEqual(sum(1 for i in log if i["item"] == "user"), 1)
        tools = [i["data"] for i in log if i["item"] in ("tool.call", "tool.result")]
        self.assertTrue(tools)
        for data in tools:
            self.assertIsInstance(data.get("ts"), int, data)
            self.assertGreater(data["ts"], 10**12, data)

    def test_a_typed_child_row_names_its_agent_type(self):
        """The row carries the child's agent type, read from its
        `session` item, so the Background tasks card can say which agent
        runs; an untyped session's row carries none."""
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        conn.request("GET", "/sessions", headers={"Authorization": f"Bearer {TOKEN}"})
        rows = {r["id"]: r for r in json.loads(conn.getresponse().read())}
        conn.close()
        self.assertEqual(rows["ses_dev0003"]["agent"], "reviewer")
        self.assertIsNone(rows[SESSION_ID]["agent"])

    def test_a_created_session_reports_its_times_as_unix_seconds_in_a_string(self):
        """The real server writes `started_at` and `ended_at` as
        unix seconds in a string (`ids::now_string`), and the usage panel's
        history reads them that way; a session made here reports the same,
        so the fixture cannot hide a client that only parses ISO text."""
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        conn.request("POST", "/sessions", body=b"{}", headers=headers)
        sid = json.loads(conn.getresponse().read())["id"]
        conn.request("GET", "/sessions", headers=headers)
        rows = {r["id"]: r for r in json.loads(conn.getresponse().read())}
        conn.close()
        self.assertTrue(rows[sid]["started_at"].isdigit())


class RenameAndDeleteTest(unittest.TestCase):
    """The fake server mirrors the session rename and delete routes, so the browser
    harness exercises the same statuses the real server returns: rename
    trims and caps at 200 characters, delete drops the row and a browser on
    another port may send the DELETE at all (its preflight allows it)."""

    server = None
    setUpClass = ReplayThenFollowTest.setUpClass
    tearDownClass = ReplayThenFollowTest.tearDownClass

    def _call(self, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
        payload = json.dumps(body) if body is not None else None
        conn.request(
            method,
            path,
            body=payload,
            headers={"Authorization": f"Bearer {TOKEN}", **(headers or {})},
        )
        resp = conn.getresponse()
        text = resp.read().decode()
        allowed = resp.getheader("Access-Control-Allow-Methods") or ""
        conn.close()
        return resp.status, text, allowed

    def _row(self, sid):
        _, text, _ = self._call("GET", "/sessions")
        return next((r for r in json.loads(text) if r["id"] == sid), None)

    def test_rename_trims_and_refuses_blank_or_long_titles(self):
        _, text, _ = self._call("POST", "/sessions", {"capability": "default"})
        sid = json.loads(text)["id"]
        status, _, _ = self._call("POST", f"/sessions/{sid}/rename", {"title": "  Named  "})
        self.assertLess(status, 300)
        self.assertEqual(self._row(sid)["title"], "Named")
        # U+0085 (NEL) is a C1 control the real server's `is_control` refuses.
        for bad in ("", "   ", "t" * 201, "a\nb", "a\u0085b", "a b", "a b",
                    "​", " ‍﻿ "):
            status, _, _ = self._call("POST", f"/sessions/{sid}/rename", {"title": bad})
            self.assertEqual(status, 400, repr(bad))
        status, text, _ = self._call("POST", f"/sessions/{sid}/rename", {"title": "a\tb"})
        self.assertEqual(status, 400)
        self.assertEqual(json.loads(text), {"error": "title may not contain control characters"})
        status, text, _ = self._call("POST", "/sessions/ses_nope/rename", {"title": "x"})
        self.assertEqual((status, text), (404, ""), "an empty 404, as the real route sends")

    def test_delete_drops_the_row_and_its_preflight_allows_delete(self):
        _, text, _ = self._call("POST", "/sessions", {"capability": "default"})
        sid = json.loads(text)["id"]
        _, _, allowed = self._call(
            "OPTIONS", f"/sessions/{sid}", headers={"Origin": "http://127.0.0.1:8000"}
        )
        self.assertIn("DELETE", allowed)
        status, _, _ = self._call("DELETE", f"/sessions/{sid}")
        self.assertLess(status, 300)
        self.assertIsNone(self._row(sid))
        status, _, _ = self._call("GET", f"/sessions/{sid}")
        self.assertEqual(status, 404)
        status, text, _ = self._call("DELETE", f"/sessions/{sid}")
        self.assertEqual((status, text), (404, ""), "an empty 404, as the real route sends")


class PluginsTest(unittest.TestCase):
    """The fake server hands out the real hello bundle and the
    same row, settings and toggle shapes as `omnix serve`, so the dev page
    loads what the crate embeds."""

    server = None
    setUpClass = ReplayThenFollowTest.setUpClass
    tearDownClass = ReplayThenFollowTest.tearDownClass
    _call = RenameAndDeleteTest._call

    def test_the_row_bundle_settings_and_toggle(self):
        status, text, _ = self._call("GET", "/plugins")
        self.assertEqual(status, 200)
        row = json.loads(text)[0]
        self.assertEqual(row["ui"]["script"], "plugin.js")
        status, text, _ = self._call("GET", "/plugins/hello/ui/plugin.js")
        self.assertEqual(status, 200)
        self.assertIn("window.omnix.plugins.register", text)
        self.assertEqual(self._call("GET", "/plugins/hello/ui/../../sessions")[:2], (404, ""))
        self.assertEqual(self._call("POST", "/plugins/hello/settings", {"greeting": 7})[0], 400)
        # A partial post merges over what is stored, as the host's does.
        status, text, _ = self._call("POST", "/plugins/hello/settings", {"loud": True})
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(text)["greeting"], "Hello")
        self.assertEqual(self._call("POST", "/plugins/hello/settings", {})[0], 200)
        self._call("POST", "/plugins/hello/settings", {"greeting": "Hi"})
        self.assertEqual(json.loads(self._call("GET", "/plugins/hello/greet?name=Ada")[1])["greeting"], "Hi, Ada")
        self._call("POST", "/plugins/hello/disable", {})
        self.assertEqual(self._call("GET", "/plugins/hello/greet")[0], 404)
        self._call("POST", "/plugins/hello/enable", {})
        self.assertEqual(self._call("GET", "/plugins/hello/greet")[0], 200)
        self._call("POST", "/plugins/hello/settings", {"greeting": "Hello"})

    def test_the_fake_row_is_the_crates_own(self):
        """The fake's name, description and tool are hello's own words, so
        the two cannot drift apart unnoticed; the version is read from its
        Cargo.toml."""
        import fake_plugins
        row = fake_plugins._row()
        lib = (fake_plugins.HELLO / "src" / "lib.rs").read_text(encoding="utf-8")
        for text in (row["name"], row["description"], row["tools"][0]["name"], row["tools"][0]["description"]):
            self.assertIn(json.dumps(text), lib)
        schema = row["tools"][0]["input_schema"]
        self.assertEqual(schema["required"], ["text"])
        self.assertIs(schema["additionalProperties"], False)
        self.assertNotIn("name", row["ui"])


class ForkRulesTest(unittest.TestCase):
    """The fake's `fork_session` follows `Sessions::fork`'s rules, so the
    harness tests prove the real server's, not the fake's own."""

    @classmethod
    def setUpClass(cls):
        sys.path.insert(0, str(HERE))
        import fake_server

        cls.fake = fake_server

    def _source(self, items, running=False):
        source = self.fake.Session("ses_src")
        source.turn_started = running
        source.log += [{"item": kind, "data": data} for kind, data in items]
        self.fake.sessions["ses_src"] = source
        return source

    def _fork(self, source, at=None):
        status, body = self.fake.fork_session("ses_src", source, at)
        self.assertEqual(status, 200, body)
        return self.fake.sessions[body["id"]].log

    def test_an_unallowed_approval_or_an_unlogged_call_is_not_run(self):
        source = self._source([
            ("user", {"text": "go"}),
            ("assistant", {"content": [{"type": "tool_use", "id": "b1", "name": "Read", "input": {}}]}),
            ("tool.call", {"id": "c1", "name": "apply_patch", "input": {}}),
            ("approval.needed", {"approval_id": "a", "tool_call_id": "c1", "name": "apply_patch", "input": {}}),
            ("tool.call", {"id": "c2", "name": "run_command", "input": {}}),
            ("tool.call", {"id": "c3", "name": "run_command", "input": {}}),
            ("approval.needed", {"approval_id": "b", "tool_call_id": "c3", "name": "run_command", "input": {}}),
            ("decision", {"tool_call_id": "c3", "name": "run_command", "allow": True}),
        ])
        log = self._fork(source, len(source.log) - 2)
        closed = {i["data"]["id"]: i["data"]["forked"] for i in log if i["item"] == "tool.result"}
        self.assertEqual(
            closed, {"b1": "not_run", "c1": "not_run", "c2": "unknown", "c3": "unknown"}
        )

    def test_a_denied_approval_is_not_run(self):
        source = self._source([
            ("user", {"text": "go"}),
            ("tool.call", {"id": "c1", "name": "run_command", "input": {}}),
            ("approval.needed", {"approval_id": "a", "tool_call_id": "c1", "name": "run_command", "input": {}}),
            ("decision", {"tool_call_id": "c1", "name": "run_command", "allow": False}),
        ])
        log = self._fork(source, len(source.log) - 2)
        self.assertEqual(log[-1]["data"]["forked"], "not_run")
        self.assertTrue(log[-1]["data"]["content"].startswith("Not run"))

    def test_a_delegated_result_keeps_the_words_before_it(self):
        source = self._source([
            ("user", {"text": "go"}),
            ("text.delta", {"text": "Let me check. "}),
            ("tool.call", {"id": "t1", "name": "Bash", "input": {}, "delegated": True}),
            ("tool.result", {"id": "t1", "is_error": False, "content": "ok", "delegated": True}),
            ("text.delta", {"text": "Done"}),
        ])
        log = self._fork(source)
        self.assertEqual(log[-1]["data"]["content"][0]["text"], "Let me check. Done")

    def test_a_bridge_result_keeps_the_words_before_it(self):
        source = self._source([
            ("user", {"text": "go"}),
            ("text.delta", {"text": "Let me read the config. "}),
            ("tool.call", {"id": "b1", "name": "read_file", "input": {}}),
            ("tool.result", {"id": "b1", "is_error": False, "content": "port = 8080"}),
            ("text.delta", {"text": "It sets port 8080."}),
        ])
        log = self._fork(source)
        self.assertEqual(
            log[-1]["data"]["content"][0]["text"], "Let me read the config. It sets port 8080."
        )

    def test_only_a_background_child_with_no_agent_done_is_settled(self):
        def spawn(sid, child, args):
            return [
                ("tool.call", {"id": sid, "name": "spawn_agent", "input": args}),
                ("tool.result", {"id": sid, "name": "spawn_agent", "is_error": False,
                                 "content": {"child_id": child, "text": None}}),
            ]
        source = self._source([
            ("user", {"text": "scout"}),
            *spawn("s1", "done", {"background": True}),
            *spawn("s2", "busy", {"run_in_background": True}),
            *spawn("s3", "failed", {"background": False}),
            *spawn("s4", "aborted", {}),
            ("tool.call", {"id": "d1", "name": "agent_done", "input": {"child_id": "done"}}),
            ("tool.result", {"id": "d1", "name": "agent_done", "is_error": False,
                             "content": {"child_id": "done", "text": None}}),
        ])
        log = self._fork(source)
        added = log[next(n for n, i in enumerate(log) if i["item"] == "fork") + 1:]
        self.assertEqual([i["item"] for i in added], ["tool.call", "tool.result"])
        self.assertEqual(added[0]["data"]["input"], {"child_id": "busy"})
        self.assertEqual(added[1]["data"]["forked"], "source")

    def test_a_parked_spawn_is_judged_by_the_input_it_ran_with(self):
        def spawn(sid, child, asked, ran):
            return [
                ("tool.call", {"id": sid, "name": "spawn_agent", "input": asked}),
                ("approval.needed", {"approval_id": f"a{sid}", "tool_call_id": sid,
                                     "name": "spawn_agent", "input": ran}),
                ("decision", {"tool_call_id": sid, "name": "spawn_agent", "allow": True}),
                ("tool.result", {"id": sid, "name": "spawn_agent", "is_error": False,
                                 "content": {"child_id": child, "text": None}}),
            ]
        source = self._source([
            ("user", {"text": "scout"}),
            *spawn("s1", "hooked", {}, {"run_in_background": True}),
            *spawn("s2", "held", {"background": True}, {"background": False}),
        ])
        log = self._fork(source)
        added = log[next(n for n, i in enumerate(log) if i["item"] == "fork") + 1:]
        self.assertEqual([i["item"] for i in added], ["tool.call", "tool.result"])
        self.assertEqual(added[0]["data"]["input"], {"child_id": "hooked"})

    def test_a_split_reply_comes_before_a_background_childs_hand_back(self):
        source = self._source([
            ("user", {"text": "scout"}),
            ("assistant", {"role": "assistant", "content": [
                {"type": "tool_use", "id": "s1", "name": "spawn_agent", "input": {}}]}),
            ("tool.call", {"id": "s1", "name": "spawn_agent", "input": {"background": True}}),
            ("tool.result", {"id": "s1", "name": "spawn_agent", "is_error": False,
                             "content": {"child_id": "busy", "text": None}}),
            ("text.delta", {"text": "Scout started, "}),
        ])
        log = self._fork(source)
        added = log[next(n for n, i in enumerate(log) if i["item"] == "fork") + 1:]
        self.assertEqual([i["item"] for i in added], ["assistant", "tool.call", "tool.result"])
        self.assertEqual(added[0]["data"]["content"][0]["text"], "Scout started, ")

    def test_at_item_counts_a_run_of_deltas_as_one_item(self):
        """The fake forks by the array `GET /sessions/{id}`
        returns, as the real server does, so a cut past a run of deltas
        copies the whole reply and its `turn.done`."""
        source = self._source([
            ("user", {"text": "first"}),
            ("text.delta", {"text": "half "}),
            ("text.delta", {"text": "said"}),
            ("assistant", {"role": "assistant", "content": [{"type": "text", "text": "half said"}]}),
            ("turn.done", {"stop": {"type": "end_turn"}}),
            ("user", {"text": "second"}),
        ])
        opened = self.fake.merged(source.log)
        at = [i.get("item") for i in opened].index("turn.done")
        self.assertEqual(at, 5)
        self.assertEqual(opened[3], {"item": "text.delta", "data": {"text": "half said"}})
        log = self._fork(source, at)
        kinds = [i.get("item") for i in log[1:]]
        self.assertEqual(
            kinds, ["session", "user", "text.delta", "text.delta", "assistant", "turn.done", "fork"]
        )
        self.assertEqual(log[-1]["data"]["at_item"], at)

    def test_a_call_with_null_input_does_not_break_the_fork(self):
        source = self._source([
            ("user", {"text": "go"}),
            ("tool.call", {"id": "c1", "name": "agent_done", "input": None}),
            ("tool.result", {"id": "c1", "name": "agent_done", "is_error": True, "content": "bad"}),
        ])
        log = self._fork(source)
        self.assertEqual(log[-1]["item"], "fork")

    def test_a_cut_at_the_header_keeps_the_session_item_and_its_cwd(self):
        source = self._source([("user", {"text": "go"})])
        log = self._fork(source, 0)
        self.assertEqual([i["item"] for i in log[1:]], ["session", "fork"])
        self.assertEqual(log[1]["data"]["cwd"], source.cwd)

    def test_a_bridge_park_is_busy_and_the_title_is_cut(self):
        source = self._source([
            ("user", {"text": "é" * 300}),
            ("tool.call", {"id": "t1", "name": "Edit", "input": {}, "delegated": True}),
            ("approval.needed", {"approval_id": "a", "tool_call_id": "t1", "name": "Edit",
                                 "input": {}, "bridge": True}),
        ], running=True)
        status, _ = self.fake.fork_session("ses_src", source, None)
        self.assertEqual(status, 409)
        source.title_override = "x" * 300
        log = self._fork(source, 1)
        fork_id = next(sid for sid, s in self.fake.sessions.items() if s.log is log)
        self.assertEqual(len(self.fake.sessions[fork_id].title_override), 200)


def _parse_frame(frame):
    kind = "message"
    data_lines = []
    for line in frame.splitlines():
        if line.startswith("event:"):
            kind = line[len("event:") :].strip()
        elif line.startswith("data:"):
            data_lines.append(line[len("data:") :].strip())
    data = json.loads("\n".join(data_lines)) if data_lines else {}
    return {"item": kind, "data": data}


if __name__ == "__main__":
    unittest.main()
