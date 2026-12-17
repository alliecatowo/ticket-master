"""Offline publisher checks. The inline script is tested with every GitHub call replaced."""

import base64
import http.client
import json
import os
from copy import deepcopy
from pathlib import Path
from textwrap import dedent
import unittest
from unittest.mock import patch

from test_review import BASE, ENV, HEAD, JOBS, PR, RULES, RUN

WORKFLOW = Path(__file__).resolve().parents[1] / "workflows/approvabot-pr.yml"
SCRIPT = dedent(WORKFLOW.read_text().split("        run: |\n")[-1])


class TestPublisher(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch("socket.socket", side_effect=AssertionError("No network")))
        self.script = {"__name__": "test"}
        exec(compile(SCRIPT, "<publisher>", "exec"), self.script)
        self.transport = self.script["api"]
        self.script["api"] = self.api
        self.reviews = []
        self.jobs = deepcopy(JOBS)
        self.live = dict(deepcopy(PR), mergeable=True, mergeable_state="clean")
        self.rules = deepcopy(RULES)
        summary = f"PR #9 report\nHead `{HEAD}` on base `{BASE}`"
        self.env = dict(ENV, CLEAN="true", REPORT=base64.b64encode(summary.encode()).decode())

    def api(self, path, data=None):
        if data is not None:
            self.assertEqual(path, "/pulls/9/reviews")
            self.assertEqual(data["commit_id"], HEAD)
            self.assertIn("Automated review", data["body"])
            review = dict(data, user={"login": "github-actions[bot]"}, state=data["event"] + "D")
            if data["event"] == "COMMENT":
                review["state"] = "COMMENTED"
            self.reviews.append(review)
            return review
        return {
            "/pulls/9/reviews?per_page=100": self.reviews,
            "/pulls/9": self.live,
            "/rules/branches/main": self.rules,
            "/branches/main": {"commit": {"sha": BASE}, "protected": True, "protection": {"enabled": False}},
            "/actions/runs/10": RUN,
            "/actions/runs/10/jobs?per_page=100": {"jobs": self.jobs},
        }[path]

    def test_create_review_http_contract(self):
        # Exercise the real HTTP adapter, with only the socket-facing connection replaced.
        with patch.dict(os.environ, PUBLISH_TOKEN="offline"), patch.object(http.client, "HTTPSConnection") as tls:
            conn = tls.return_value
            response = conn.getresponse.return_value
            response.status = 200
            response.getheader.return_value = None
            for event, state in (("COMMENT", "COMMENTED"), ("APPROVE", "APPROVED")):
                payload = {"event": event, "commit_id": HEAD, "body": "Fixture"}
                reply = {"state": state, "commit_id": HEAD, "user": {"login": "github-actions[bot]"}}
                response.read.return_value = json.dumps(reply).encode()
                self.assertEqual(self.transport("/pulls/9/reviews", payload), reply)
                request = conn.request.call_args
                self.assertEqual(request.args, ("POST", "/repos/alliecatowo/ticket-master/pulls/9/reviews"))
                self.assertEqual(json.loads(request.kwargs["body"]), payload)
            for status in (302, 403, 422, 500):
                response.status = status
                self.assertRaises(ValueError, self.transport, "/pulls/9/reviews", payload)
            self.assertEqual(conn.request.call_count, 6)
            self.assertEqual(conn.close.call_count, 6)

    def test_exact_clean_and_idempotent(self):
        self.script["publish"](self.env)
        self.script["publish"](self.env)
        self.assertEqual([r["event"] for r in self.reviews], ["APPROVE"])

    def test_no_publication_when_stale(self):
        for key, value in (("GITHUB_EVENT_NAME", "other"), ("HEAD_SHA", "f" * 40),
                           ("GITHUB_RUN_ATTEMPT", "2"), ("REPORT", "")):
            self.assertRaises(ValueError, self.script["publish"], dict(self.env, **{key: value}))
        self.live["head"]["sha"] = "d" * 40
        self.assertRaises(ValueError, self.script["publish"], self.env)
        self.assertFalse(self.reviews)

    def test_comment_only(self):
        for key, value in (("CLEAN", "false"),):
            self.reviews.clear()
            self.script["publish"](dict(self.env, **{key: value}))
            self.assertEqual(self.reviews[0]["event"], "COMMENT")

    def test_never_approve_draft(self):
        self.live["draft"] = True
        self.script["publish"](self.env)
        self.assertEqual(self.reviews[0]["event"], "COMMENT")

    def test_required_human_rule(self):
        self.rules.append({"type": "pull_request"})
        self.script["publish"](self.env)
        self.assertEqual(self.reviews[0]["event"], "COMMENT")

    def test_missing_stale_failed_and_pending_ci(self):
        for override in ({"name": "other"}, {"head_sha": BASE}, {"conclusion": "failure"},
                         {"conclusion": None}, {"run_attempt": 2}):
            self.reviews.clear()
            self.jobs[0] = dict(dict(name=JOBS[0]["name"], head_sha=HEAD, conclusion="success", run_attempt=1), **override)
            self.script["publish"](self.env)
            self.assertEqual(self.reviews[0]["event"], "COMMENT")


if __name__ == "__main__":
    unittest.main()
