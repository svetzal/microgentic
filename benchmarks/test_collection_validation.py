"""In-memory regression coverage for the collection validator."""

from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

from collection_validation import OriginalTestsChanged, verify_original_tests


PYTHON_ORIGINAL = (
    b"100644 blob aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ttests/test_igel/test_igel.py\0"
)
PYTHON_CHANGED = (
    b"100644 blob bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\ttests/test_igel/test_igel.py\0"
)
SHELL_ORIGINAL = b"100644 blob cccccccccccccccccccccccccccccccccccccccc\ttests/test.sh\0"
ADDED_TEST = (
    b"100644 blob dddddddddddddddddddddddddddddddddddddddd\ttests/test_igel/test_feature_schema.py\0"
)
PYTHON_TEST = "tests/test_igel/test_igel.py"
ADDED_PATH = "tests/test_igel/test_feature_schema.py"
ORIGINAL_ASSERTION = b"def test_one():\n    assert value > 0\n"


class CollectionValidationBoundaryTests(unittest.TestCase):
    def setUp(self):
        self.workspace = Path("/workspace")
        self.trees = {"baseline": PYTHON_ORIGINAL + SHELL_ORIGINAL}
        self.blobs = {}
        self.enterContext(
            patch("collection_validation.subprocess.check_output", side_effect=self.git)
        )
        self.checker = self.enterContext(
            patch("collection_validation.subprocess.run",
                  side_effect=AssertionError("Unexpected checker invocation"))
        )

    def git(self, command, *, cwd, timeout, stderr=None):
        self.assertEqual(cwd, self.workspace)
        self.assertEqual(timeout, 30)
        if command[:4] == ["git", "ls-tree", "-r", "-z"]:
            _, _, _, _, revision, separator, scope = command
            self.assertEqual((separator, scope, stderr), ("--", "tests/", subprocess.PIPE))
            tree = self.trees[revision]
            if isinstance(tree, subprocess.CalledProcessError):
                raise tree
            return tree
        if command[:3] == ["git", "cat-file", "blob"]:
            _, _, _, oid = command
            return self.blobs[oid]
        self.fail(f"Unexpected Git command {command!r}")

    def verify(self):
        return verify_original_tests(self.workspace, "baseline")

    def assert_rejected(self, reason, path):
        with self.assertRaises(OriginalTestsChanged) as raised:
            self.verify()
        self.assertEqual(str(raised.exception), reason + ": " + repr(path))

    def test_unchanged_tests_are_allowed(self):
        self.trees["HEAD"] = PYTHON_ORIGINAL + SHELL_ORIGINAL
        self.assertEqual(self.verify(), {
            "original_entries": 2,
            "unchanged": [PYTHON_TEST, "tests/test.sh"],
            "extended": [],
            "added_files": [],
            "canonical_replay_required": True,
        })

    def test_added_feature_schema_test_is_allowed(self):
        self.trees["HEAD"] = PYTHON_ORIGINAL + ADDED_TEST + SHELL_ORIGINAL
        self.assertEqual(self.verify(), {
            "original_entries": 2,
            "unchanged": [PYTHON_TEST, "tests/test.sh"],
            "extended": [],
            "added_files": [ADDED_PATH],
            "canonical_replay_required": True,
        })

    def test_valid_extension_preserves_the_full_receipt(self):
        self.trees["collected"] = PYTHON_CHANGED + ADDED_TEST + SHELL_ORIGINAL
        self.blobs = {
            "a" * 40: ORIGINAL_ASSERTION,
            "b" * 40: b"def test_one():\n    assert value > 0 and value < 10\n",
        }
        self.assertEqual(verify_original_tests(self.workspace, "baseline", "collected"), {
            "original_entries": 2,
            "unchanged": ["tests/test.sh"],
            "extended": [PYTHON_TEST],
            "added_files": [ADDED_PATH],
            "canonical_replay_required": True,
        })

    def test_original_modified_even_with_added_test_is_rejected(self):
        self.trees["HEAD"] = PYTHON_CHANGED + ADDED_TEST + SHELL_ORIGINAL
        self.blobs = {
            "a" * 40: ORIGINAL_ASSERTION,
            "b" * 40: b"def test_one():\n    assert True\n",
        }
        self.assert_rejected("Original assertions not demonstrably preserved", PYTHON_TEST)

    def test_original_deletion_is_rejected(self):
        self.trees["HEAD"] = SHELL_ORIGINAL
        self.assert_rejected("Original test deleted/renamed/mode/type changed", PYTHON_TEST)

    def test_original_rename_is_rejected(self):
        self.trees["HEAD"] = (
            b"100644 blob aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ttests/test_igel/renamed.py\0"
            + SHELL_ORIGINAL
        )
        self.assert_rejected("Original test deleted/renamed/mode/type changed", PYTHON_TEST)

    def test_original_mode_change_is_rejected(self):
        self.trees["HEAD"] = PYTHON_ORIGINAL + (
            b"100755 blob cccccccccccccccccccccccccccccccccccccccc\ttests/test.sh\0"
        )
        self.assert_rejected("Original test deleted/renamed/mode/type changed", "tests/test.sh")

    def test_original_symlink_replacement_is_rejected(self):
        self.trees["HEAD"] = PYTHON_ORIGINAL + (
            b"120000 blob eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\ttests/test.sh\0"
        )
        self.assert_rejected("Original test deleted/renamed/mode/type changed", "tests/test.sh")

    def test_invalid_baseline_fails_closed(self):
        error = subprocess.CalledProcessError(
            128, ["git", "ls-tree", "-r", "-z", "missing-baseline", "--", "tests/"],
            stderr=b"fatal: Not a valid object name missing-baseline\n",
        )
        self.trees = {"missing-baseline": error}
        with self.assertRaises(subprocess.CalledProcessError) as raised:
            verify_original_tests(self.workspace, "missing-baseline")
        self.assertIs(raised.exception, error)

    def test_tab_and_newline_paths_are_not_split(self):
        path = "tests/tab\tnewline\n.py"
        self.trees = {
            "baseline": b"100644 blob aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ttests/tab\tnewline\n.py\0",
            "HEAD": b"100644 blob bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\ttests/tab\tnewline\n.py\0",
        }
        self.blobs = {
            "a" * 40: ORIGINAL_ASSERTION,
            "b" * 40: b"def test_one():\n    assert value > 0 and value < 10\n",
            "c" * 40: b"def test_one():\n    assert False\n",
        }
        self.assertEqual(self.verify(), {
            "original_entries": 1,
            "unchanged": [],
            "extended": [path],
            "added_files": [],
            "canonical_replay_required": True,
        })

        self.trees["HEAD"] = (
            b"100644 blob cccccccccccccccccccccccccccccccccccccccc\ttests/tab\tnewline\n.py\0"
        )
        self.assert_rejected("Original assertions not demonstrably preserved", path)

    def verify_javascript(self):
        self.trees = {
            "baseline": b"100644 blob aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ttests/test.cjs\0",
            "HEAD": b"100644 blob bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\ttests/test.cjs\0",
        }
        self.blobs = {
            "a" * 40: b'test("caf\xc3\xa9", () => assert.equal(x, 1));\n',
            "b" * 40: b'test("caf\xc3\xa9", () => assert.strictEqual(x, 1));\n',
        }
        return verify_original_tests(self.workspace, "baseline", javascript_checker=["checker"])

    def test_javascript_checker_acceptance_records_the_extension(self):
        self.checker.side_effect = None
        self.checker.return_value = subprocess.CompletedProcess(
            ["checker"], 0, stdout='{"preserved": true}',
        )
        self.assertEqual(self.verify_javascript(), {
            "original_entries": 1,
            "unchanged": [],
            "extended": ["tests/test.cjs"],
            "added_files": [],
            "canonical_replay_required": True,
        })
        self.checker.assert_called_once_with(
            ["checker"],
            input=(
                r'{"original": "test(\"caf\u00e9\", () => assert.equal(x, 1));\n", '
                r'"collected": "test(\"caf\u00e9\", () => assert.strictEqual(x, 1));\n"}'
            ),
            text=True, capture_output=True, timeout=60, check=True,
        )

    def test_javascript_checker_rejection_fails_closed(self):
        self.checker.side_effect = None
        for stdout in ('{"preserved": false}', '{"preserved": "true"}'):
            with self.subTest(stdout=stdout):
                self.checker.return_value = subprocess.CompletedProcess(
                    ["checker"], 0, stdout=stdout,
                )
                with self.assertRaises(OriginalTestsChanged) as raised:
                    self.verify_javascript()
                self.assertEqual(
                    str(raised.exception),
                    "Original assertions not demonstrably preserved: 'tests/test.cjs'",
                )

    def test_javascript_checker_command_failure_is_propagated(self):
        error = subprocess.CalledProcessError(2, ["checker"], stderr="Invalid JavaScript")
        self.checker.side_effect = error
        with self.assertRaises(subprocess.CalledProcessError) as raised:
            self.verify_javascript()
        self.assertIs(raised.exception, error)


class TestExtensions(unittest.TestCase):
    def test_python_new_test_in_existing_file(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    assert 1 == 1\n'
        new=old+'\ndef test_two():\n    assert 2 == 2\n'
        self.assertTrue(python_tests_extend(old,new))

    def test_python_extra_assertion_and_conjunction(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    assert value > 0\n'
        new='def test_one():\n    assert value > 0 and value < 10\n    assert value != 5\n'
        self.assertTrue(python_tests_extend(old,new))

    def test_python_loop_cases_can_be_appended(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    for v in [1, 2]:\n        assert v > 0\n'
        new=old.replace('[1, 2]', '[1, 2, 3]')
        self.assertTrue(python_tests_extend(old,new))

    def test_python_appended_arrange_act_assert_allowed(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    main(["old"])\n    assert output == "old"\n'
        new=old+'    main(["new"])\n    extra = 2\n    assert extra == 2\n'
        self.assertTrue(python_tests_extend(old,new))

    def test_appended_checks_can_rebind_function_locals(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    response, body = request("old")\n    assert body == "old"\n'
        self.assertTrue(python_tests_extend(old,old+'    response, body = request("new")\n    assert body == "new"\n'))

    def test_appended_checks_cannot_rebind_declared_globals(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    global value\n    value = 1\n    assert value == 1\n'
        self.assertFalse(python_tests_extend(old,old+'    value = 2\n    assert value == 2\n'))

    def test_python_parametrization_extension(self):
        from collection_validation import python_tests_extend
        old='import pytest\n@pytest.mark.parametrize("x", [1, 2])\ndef test_one(x):\n    assert x > 0\n'
        self.assertTrue(python_tests_extend(old,old.replace('[1, 2]','[1, 2, 3]')))
        self.assertFalse(python_tests_extend(old,old.replace('[1, 2]','[1]')))
        self.assertFalse(python_tests_extend(old,old.replace('@pytest.mark.parametrize', '@pytest.mark.skip\n@pytest.mark.parametrize')))

    def test_python_weakenings_and_bypasses_rejected(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    assert value > 0\n'
        for new in ['def test_one():\n    assert True\n',
                    'def test_one():\n    assert value > 0 or True\n',
                    'def test_one():\n    return\n    assert value > 0\n',
                    'def test_one():\n    if False:\n        assert value > 0\n',
                    '@pytest.mark.skip\ndef test_one():\n    assert value > 0\n',
                    'def test_renamed():\n    assert value > 0\n',
                    'def test_one():\n    try:\n        assert value > 0\n    except AssertionError:\n        pass\n',
                    'def test_one():\n    assert value >= 0\n',
                    'from helper import value\n'+old]:
            with self.subTest(new=new):self.assertFalse(python_tests_extend(old,new))

    def test_python_removed_loop_case_rejected(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    for v in [1, 2]:\n        assert v > 0\n'
        self.assertFalse(python_tests_extend(old,old.replace('[1, 2]','[1]')))

    def test_added_test_cannot_shadow_an_original_import(self):
        from collection_validation import python_tests_extend
        old='from helper import test_target\ndef test_original():\n    assert test_target() == 1\n'
        self.assertFalse(python_tests_extend(old,old+'def test_target():\n    return 1\n'))

    def test_new_import_does_not_shadow_original_test_bindings(self):
        from collection_validation import python_tests_extend
        old='def test_one():\n    assert value > 0\n'
        self.assertFalse(python_tests_extend(old,'from helper import value\n'+old))
        self.assertTrue(python_tests_extend(old,'import pytest\n'+old))
