"""Regression cases for old accepted calls and descriptor binding."""

import inspect
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "compat"))
from legacy_api import describe
from surface_shapes import shape_changes


def compare(before, after, *, method=False):
    old = describe(before, method, {}, True)
    new = describe(after, method, {}, True)
    return shape_changes(old, new)


class SurfaceCases(unittest.TestCase):
    def test_extra_optional_keyword_preserves_calls(self):
        def old(a, /, b=None):
            pass

        def new(a, /, b=None, *, dialect=None):
            pass

        self.assertEqual(
            [k for k, _ in compare(old, new)], ["compatible signature change"]
        )

    def test_positional_call_and_old_keyword_rejection(self):
        def old(a, b=1, **kwargs):
            pass

        def keyword_only(a, *, b=1, **kwargs):
            pass

        def drops_extras(a, b=1):
            pass

        self.assertIn("p0, p1", compare(old, keyword_only)[0][1])
        self.assertEqual(compare(old, drops_extras)[0][0], "rejected call")

    def test_binding_and_default_changes(self):
        def old(a=0, b=None):
            pass

        def new(b=None, a=None):
            pass

        self.assertEqual(
            {k for k, _ in compare(old, new)},
            {"changed default", "changed argument binding", "rejected call"},
        )

    def test_varargs_and_callback_execution(self):
        def old(*args):
            pass

        async def new(first=None):
            pass

        self.assertEqual(
            {k for k, _ in compare(old, new)},
            {"rejected call", "changed execution", "changed argument binding"},
        )

    def test_static_to_class_method_preserves_zero_argument_call(self):
        class Old:
            @staticmethod
            def path():
                pass

        class New:
            @classmethod
            def path(cls):
                pass

        changes = compare(
            inspect.getattr_static(Old, "path"),
            inspect.getattr_static(New, "path"),
            method=True,
        )
        self.assertEqual(changes, [("changed binding", "staticmethod -> classmethod")])

    def test_positional_only_default_and_independent_extra_keyword(self):
        def old(a=0, /, **extras):
            pass

        def renamed(b=1, /, **extras):
            pass

        def restricted(a=0, /):
            pass

        self.assertIn("changed default", {k for k, _ in compare(old, renamed)})
        self.assertIn("rejected call", {k for k, _ in compare(old, restricted)})

    def test_generic_transport_wrapper_is_not_evidence_of_forwarding_behavior(self):
        def old(phone, *, code=None):
            pass

        def new(*args, **kwargs):
            pass

        self.assertEqual(compare(old, new)[0][0], "variadic forwarding")

    def test_lost_registered_callback_and_property_setter(self):
        class Handler:
            def __call__(self, *args, **kwargs):
                raise AssertionError("the checker invoked a handler")

        def old(message, *, context=None):
            pass

        def new(message):
            pass

        obj = Handler()
        a = describe(obj, False, {id(obj): old}, True)
        b = describe(obj, False, {id(obj): new}, True)
        reasons = shape_changes(a, b)
        self.assertEqual(reasons[0][0], "rejected call")
        self.assertIn("handler:", reasons[0][1])

        prop = property(lambda self: 1, lambda self, value: None)
        reasons = compare(prop, property(prop.fget))
        self.assertIn(("missing accessor or handler", "set"), reasons)


if __name__ == "__main__":
    unittest.main()
