"""Small CI slice of the real offline long-running worker soak."""

import unittest
from types import SimpleNamespace

if __package__:
    from .soak import stage
else:
    from soak import stage


class LongRunningWorkerTests(unittest.TestCase):
    def test_replies_survive_load_quiet_reload_and_faults(self):
        settings = SimpleNamespace(updates=96, windows=2, quiet=0.08, deadline=6)
        result = stage(settings, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("96 mixed inputs", result.stdout)
        self.assertIn("2 reload/disable/enable cycles", result.stdout)
        self.assertIn("zero network connects", result.stdout)
        print(result.stdout.strip(), flush=True)


if __name__ == "__main__":
    unittest.main()
