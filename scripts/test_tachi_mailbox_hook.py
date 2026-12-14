"""Offline lifecycle checks for the per-prompt mailbox transport."""
import io
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tachi_mailbox_hook import deliver


def reply(body=b"", session=None):
    response = io.BytesIO(body)
    response.headers = {"Mcp-Session-Id": session} if session else {}
    return response


def received(messages):
    content = [{"text": json.dumps({"messages": messages})}]
    return reply(json.dumps({"result": {"content": content}}).encode())


class MailboxHookTests(unittest.TestCase):
    def setUp(self):
        opener = patch("urllib.request.build_opener")
        self.addCleanup(opener.stop)
        self.open = opener.start().return_value.open
        self.event = {"hook_event_name": "UserPromptSubmit", "cwd": str(Path.cwd())}
        self.url = "http://127.0.0.1:1234/mcp"

    def run_hook(self, *responses):
        self.open.side_effect = responses
        return deliver(self.event, self.url, "fixture")

    def test_delete_timeout_does_not_lose_consumed_message_or_retry(self):
        output = self.run_hook(reply(b'{"result":{"protocolVersion":"2025-06-18"}}', "owned"),
                               reply(session="other"), received(["peer message"]), TimeoutError())
        self.assertIn('["peer message"]', output["hookSpecificOutput"]["additionalContext"])
        requests = [call.args[0] for call in self.open.call_args_list]
        self.assertEqual([r.method for r in requests], ["POST", "POST", "POST", "DELETE"])
        self.assertEqual([r.get_header("Mcp-session-id") for r in requests], [None, "owned", "owned", "owned"])
        self.assertEqual(requests[-1].get_header("Mcp-protocol-version"), "2025-06-18")
        self.assertEqual(requests[-1].full_url, self.url)
        self.assertIsNone(requests[-1].data)
        self.assertLessEqual(self.open.call_args.kwargs["timeout"], 1)

    def test_cleanup_after_initialize_body_failure_preserves_error(self):
        with self.assertRaises(json.JSONDecodeError):
            self.run_hook(reply(b"{", "owned"), ValueError("redirect refused"))
        self.assertEqual(self.open.call_args.args[0].method, "DELETE")
        self.assertEqual(self.open.call_args.args[0].get_header("Mcp-session-id"), "owned")

    def test_receive_disconnect_closes_without_retry(self):
        with self.assertRaisesRegex(ConnectionError, "receive interrupted"):
            self.run_hook(reply(b"{}", "owned"), reply(), ConnectionError("receive interrupted"), reply())
        self.assertEqual(self.open.call_count, 4)
        self.assertEqual(self.open.call_args.args[0].method, "DELETE")

    def test_empty_mailbox_still_closes(self):
        self.assertIsNone(self.run_hook(reply(b"{}", "owned"), reply(), received([]), reply()))
        self.assertEqual(self.open.call_args.args[0].method, "DELETE")

    def test_no_initialize_session_never_deletes_later_id(self):
        self.assertIsNone(self.run_hook(reply(b"{}"), reply(session="other"), received([])))
        self.assertEqual(self.open.call_count, 3)


if __name__ == "__main__":
    unittest.main()
