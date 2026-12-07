from contextlib import redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import time
from types import ModuleType
import unittest
from unittest.mock import Mock, patch

import cv2
import numpy as np

from lumine2_client.cli import parse_args, select_game
from lumine2_client.model.vision_api import GEMINI_ENDPOINT, GEMINI_MODEL, parse_vision_action
from lumine2_client.run import main


PRESS = {"action": "press", "key": "E", "dx": 0, "dy": 0}


class VisionApiTests(unittest.TestCase):
    def test_action_parser_checks_bounds_and_keeps_presses_short(self):
        _, batch = parse_vision_action(json.dumps(PRESS))
        self.assertEqual([["e"], ["e"], [], [], [], []], [keys for _, keys in batch])
        _, mouse = parse_vision_action('{"action":"move_mouse","key":"","dx":-11,"dy":7}')
        self.assertEqual((-11, 7), (sum(m[0] for m, _ in mouse), sum(m[1] for m, _ in mouse)))
        _, wait = parse_vision_action('{"action":"wait","key":"","dx":0,"dy":0}')
        self.assertEqual([], wait)
        for invalid in (dict(PRESS, key="F12"), dict(PRESS, dx=True), dict(PRESS, dx=301),
                        dict(PRESS, extra="ignored"), dict(PRESS, action="click")):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                parse_vision_action(json.dumps(invalid))

    def test_vision_api_cannot_use_full_monitor_capture(self):
        with self.assertRaises(SystemExit):
            parse_args(["--vision-api", "--no-crop-window"])

    def test_unlisted_game_requires_vision_mode(self):
        with self.assertRaisesRegex(ValueError, "No prompt for game"):
            select_game(parse_args(["--game", "Endfield"]), ["cyberpunk_2077_en"])

    def test_analyze_unlisted_game_screenshot_without_opening_a_game(self):
        response = Mock(status_code=200, headers={}, content=json.dumps({"choices": [
            {"message": {"content": json.dumps(PRESS)}, "finish_reason": "stop"},
        ]}).encode())
        output = StringIO()
        with (TemporaryDirectory() as directory,
              patch.dict(os.environ, {"GEMINI_API_KEY": "example-key"}, clear=True),
              patch("lumine2_client.model.vision_api._load_dotenv"),
              patch("lumine2_client.cli.StopController") as controller,
              patch("requests.Session.post", return_value=response) as request,
              redirect_stdout(output)):
            screenshot = Path(directory) / "终末地.png"
            ok, encoded = cv2.imencode(".png", np.zeros((64, 64, 3), dtype=np.uint8))
            self.assertTrue(ok)
            screenshot.write_bytes(encoded.tobytes())
            main(["--vision-api", "--game", "明日方舟：终末地", "--vision-screenshot", str(screenshot),
                  "--instruction", "识别画面中的交互按键"])

        controller.assert_not_called()
        self.assertEqual(PRESS, json.loads(output.getvalue()))
        payload = json.loads(request.call_args.kwargs["data"])
        self.assertIn("明日方舟：终末地", payload["messages"][0]["content"])
        self.assertIn("Follow visible in-game key prompts", payload["messages"][0]["content"])
        self.assertTrue(payload["messages"][1]["content"][1]["image_url"]["url"].startswith("data:image/jpeg;base64,"))

    def test_cli_sends_screenshot_then_executes_only_valid_fresh_actions(self):
        env_module = ModuleType("lumine2_client.env.game_env")
        game = Mock()
        env_module.GeneralGameEnv = Mock(return_value=game)
        game.continuity_focus.side_effect = [12, 12, 12, 12, None]
        game.observe.side_effect = lambda: (
            np.zeros((64, 64, 3), dtype=np.uint8),
            {"observation_captured_at_unix": time.time(), "observation_age_ms": 0},
        )
        stop = Mock()
        stop.call.side_effect = lambda function, *args, **kwargs: function(*args, **kwargs)

        def response(decision):
            return Mock(status_code=200, headers={}, content=json.dumps({"choices": [
                {"message": {"content": json.dumps(decision)}, "finish_reason": "stop"},
            ]}).encode())

        with (TemporaryDirectory() as directory,
              patch.dict(sys.modules, {env_module.__name__: env_module}),
              patch.dict(os.environ, {"GEMINI_API_KEY": "example-key"}, clear=True),
              patch("lumine2_client.model.vision_api._load_dotenv"),
              patch("lumine2_client.cli.StopController") as controller,
              patch("requests.Session.post", side_effect=[response(PRESS), response(dict(PRESS, key="F12")),
                                                         response(PRESS)]) as request):
            controller.return_value.__enter__.return_value = stop
            log = Path(directory) / "vision.jsonl"
            main(["--vision-api", "--game", "cyberpunk_2077_en", "--max-steps", "3",
                  "--execution-data-path", str(log)])
            rows = [json.loads(line) for line in log.read_text().splitlines()]

        self.assertEqual(["executed", "inference_error", "discarded"], [r["action_status"] for r in rows])
        self.assertEqual(3, request.call_count)
        self.assertEqual((GEMINI_ENDPOINT,), request.call_args_list[0].args)
        sent = json.loads(request.call_args_list[0].kwargs["data"])
        self.assertEqual(GEMINI_MODEL, sent["model"])
        self.assertEqual("json_schema", sent["response_format"]["type"])
        self.assertTrue(sent["messages"][1]["content"][1]["image_url"]["url"].startswith("data:image/jpeg;base64,"))
        self.assertIn('"key": "E"', json.loads(request.call_args_list[1].kwargs["data"])
                      ["messages"][1]["content"][0]["text"])
        self.assertTrue(env_module.GeneralGameEnv.call_args.kwargs["require_window_crop"])
        game.step.assert_called_once()
        game._execute_no_op_action.assert_called_once()
        game.close.assert_called_once()
