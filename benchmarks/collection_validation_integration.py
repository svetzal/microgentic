"""Opt-in checks for real Git output and the pinned JavaScript parser."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from collection_validation import OriginalTestsChanged, verify_original_tests


class GitWiringTests(unittest.TestCase):
    def test_tab_and_newline_paths_are_not_split(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args):
                return subprocess.check_output(
                    ["git", *args], cwd=root, text=True, stderr=subprocess.PIPE,
                )

            git("init", "-q")
            git("config", "user.name", "Collection fixture")
            git("config", "user.email", "fixture@example.invalid")
            (root / "tests").mkdir()
            name = "tests/tab\tnewline\n.py"
            path = root / name
            path.write_text("assert True\n", encoding="utf-8")
            git("add", "-A")
            git("commit", "-qm", "baseline")
            baseline = git("rev-parse", "HEAD").strip()
            self.assertEqual(verify_original_tests(root, baseline)["unchanged"], [name])

            path.write_text("assert False\n", encoding="utf-8")
            git("add", "-A")
            git("commit", "-qm", "collection")
            with self.assertRaises(OriginalTestsChanged) as raised:
                verify_original_tests(root, baseline)
            self.assertEqual(
                str(raised.exception),
                "Original assertions not demonstrably preserved: " + repr(name),
            )


class JavaScriptExtensions(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        value = os.environ.get("MICROGENTIC_TEST_JS_CHECKER")
        if not value:
            raise RuntimeError("Set MICROGENTIC_TEST_JS_CHECKER to the pinned checker command")
        cls.command = json.loads(value)

    def check(self,old,new):
        result=subprocess.run(self.command,input=json.dumps({'original':old,'collected':new}),text=True,capture_output=True,check=True,timeout=60)
        return json.loads(result.stdout)['preserved']

    def test_existing_file_additions_and_stronger_cases(self):
        old="const {test}=require('node:test');const assert=require('node:assert/strict');test('bad',()=>{for(const s of ['a','b'])assert.throws(()=>parse(s),RangeError);});"
        new=old.replace("['a','b']","['a','b','c']")+"test('new',()=>{assert.equal(parse('1'),1);});"
        self.assertTrue(self.check(old,new))

    def test_strict_equality_and_extra_predicate(self):
        old="test('one',()=>{assert.equal(x,1);assert.ok(valid);});"
        self.assertTrue(self.check(old,old.replace('assert.equal','assert.strictEqual').replace('assert.ok(valid)','assert.ok(valid && ready)')))

    def test_removed_and_weakened_assertions(self):
        old="test('one',()=>{assert.equal(x,1);});"
        for new in ["test('one',()=>{});","test.skip('one',()=>{assert.equal(x,1);});","test.only('one',()=>{assert.equal(x,1);});","test('one',()=>{return;assert.equal(x,1);});","test('one',()=>{assert.equal(x,x);});","test('one',()=>{try{assert.equal(x,1);}catch(e){}});","test('renamed',()=>{assert.equal(x,1);});"]:
            with self.subTest(new=new):self.assertFalse(self.check(old,new))

    def test_parameter_cases_cannot_be_removed(self):
        old="test('bad',()=>{for(const s of ['a','b'])assert.throws(()=>parse(s),RangeError);});"
        self.assertFalse(self.check(old,old.replace("['a','b']","['a']")))

    def test_conjunction_cannot_be_replaced_with_disjunction(self):
        old="test('one',()=>{assert.ok(valid);});"
        self.assertFalse(self.check(old,old.replace('valid','valid || true')))

    def test_concise_assertion_can_gain_additional_checks_without_losing_async_wait(self):
        self.assertTrue(self.check("test('a',()=>assert.equal(x,1));", "test('a',()=>{assert.equal(x,1);assert.ok(valid);});"))
        self.assertFalse(self.check("test('a',()=>assert.rejects(run()));", "test('a',()=>{assert.rejects(run());assert.ok(valid);});"))
        self.assertFalse(self.check("test('a',function(){assert.equal(x,1);});", "test('a',()=>{assert.equal(x,1);assert.ok(valid);});"))

    def test_formatting_only_allowed(self):
        self.assertTrue(self.check("test('a',()=>{assert.equal(x,1);});",'test("a", () => { /* retained */ assert.equal(x, 1); });'))

if __name__ == "__main__":
    unittest.main()
