"""Fast contracts independent of English/Chinese copy and compiled artifacts."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("chat_probe", Path(__file__).with_name("check-release-chat.py"))
chat = importlib.util.module_from_spec(spec)
spec.loader.exec_module(chat)


class ChatContracts(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.languages = chat.catalogs()

    def test_all_shipped_locales_validate(self):
        self.assertEqual(self.languages.keys(), set(chat.LOCALES))

    def test_reworded_usage_is_valid(self):
        tr = dict(self.languages["zh-cn"], time_parameters="[可选的时间位置]")
        chat.validate_catalog("sample", tr)

    def test_missing_or_malformed_usage_is_rejected(self):
        for change in ({"time_parameters": ""}, {"time_parameters": "<required>"},
                       {"time_parameters": "[   ]"}, {"yourprune_parameters": "[optional]"},
                       {"need_permission": None}, {"id_sender": 0}):
            with self.subTest(change=change), self.assertRaises(SystemExit):
                chat.validate_catalog("sample", self.languages["zh-cn"] | change)

    def test_real_help_contract_not_a_snapshot(self):
        tr = self.languages["en"] | {"use_method": "How to use 🧭", "need_permission": "Access rule",
                                     "time_parameters": "[where or offset]"}
        row = {"permission": "modules.time"}
        fragments = [("bold", "How to use 🧭:"), ("code", ",time [where or offset]"),
                     ("bold", "Access rule:"), ("code", "modules.time")]
        def action(parts):
            text = '{} {}\n{} {}'.format(*(v for _, v in parts))
            entities = []
            cursor = 0
            for kind, value in parts:
                start = text.index(value, cursor)
                entities.append({"type": kind, "offset": len(text[:start].encode("utf-16-le")) // 2,
                                 "length": len(value.encode("utf-16-le")) // 2})
                cursor = start + len(value)
            return {"op": "edit", "message_id": 1, "chat_id": chat.CHAT, "text": text,
                    "extra": {"topic_id": chat.TOPIC, "no_webpage": True, "entities": entities}}
        chat.measure_help("time", row, action(fragments), tr)
        for idx, change in ((1, ("code", ",clock [where or offset]")),
                            (1, ("code", ",time")), (3, ("code", "system.time")),
                            (0, ("italic", fragments[0][1]))):
            pieces = fragments.copy()
            pieces[idx] = change
            with self.subTest(change=change), self.assertRaises(SystemExit):
                chat.measure_help("time", row, action(pieces), tr)


if __name__ == "__main__":
    unittest.main()
