"""Exercise the startup gate without launching a simulator."""

import json
import subprocess
import unittest
from unittest.mock import patch

import run_ios_app as app


class HomeReadinessTest(unittest.TestCase):
    def setUp(self):
        self.result = {"core_healthy": True, "ui_ready": False}
        self.alive = self.enterContext(patch.object(app, "check_alive"))
        self.capture = self.enterContext(patch.object(app, "simctl"))
        self.ocr = self.enterContext(patch.object(app.subprocess, "check_output"))
        self.enterContext(patch.object(app.time, "sleep"))

    def test_requires_all_three_tabs_on_one_screen(self):
        self.ocr.side_effect = [
            json.dumps(["首页", "书架"]), json.dumps(["我的"]), json.dumps(app.HOME_TABS)
        ]
        app.wait_for_home("device", 123, self.result)
        self.assertEqual(self.capture.call_count, 3)
        self.assertTrue(self.result["ui_ready"])

    def test_startup_error_wins_even_when_backend_is_healthy(self):
        for title in app.ERROR_TITLES:
            with self.subTest(title=title):
                self.ocr.return_value = json.dumps([*app.HOME_TABS, title])
                with self.assertRaisesRegex(RuntimeError, title):
                    app.wait_for_home("device", 123, self.result)
                self.assertFalse(self.result["ui_ready"])
                self.assertEqual(self.result["ui_status"], "startup_error")

    def test_unconfirmed_navigation_times_out(self):
        self.ocr.return_value = "[]"
        with patch.object(app.time, "monotonic", side_effect=[0, 0, 0, 0, 59, 61]):
            with self.assertRaises(TimeoutError):
                app.wait_for_home("device", 123, self.result)
        self.assertFalse(self.result["ui_ready"])
        self.assertEqual(self.result["ui_status"], "navigation_unconfirmed")

    def test_vision_failure_is_not_an_app_startup_error(self):
        self.ocr.side_effect = subprocess.CalledProcessError(1, "swift")
        with self.assertRaises(RuntimeError):
            app.wait_for_home("device", 123, self.result)
        self.assertEqual(self.result["ui_status"], "recognition_failed")
        self.assertFalse(self.result["ui_ready"])

    def test_exit_during_screenshot_blocks_success(self):
        self.ocr.return_value = json.dumps(app.HOME_TABS)
        self.alive.side_effect = [None, RuntimeError("Runner exited")]
        with self.assertRaisesRegex(RuntimeError, "Runner exited"):
            app.wait_for_home("device", 123, self.result)
        self.assertFalse(self.result["ui_ready"])


if __name__ == "__main__":
    unittest.main()
