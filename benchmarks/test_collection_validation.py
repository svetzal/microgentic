"""Regression coverage uses real Git trees, including the Generation52 shape."""

from pathlib import Path
import subprocess
import tempfile
import unittest

from collection_validation import OriginalTestsChanged, verify_original_tests


class CollectionValidationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Collection fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        (self.root / "tests/test_igel").mkdir(parents=True)
        (self.root / "tests/test_igel/test_igel.py").write_text("assert True\n")
        (self.root / "tests/test.sh").write_text("exit 0\n")
        self.commit()
        self.baseline = self.git("rev-parse", "HEAD").strip()

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True, stderr=subprocess.PIPE)

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "fixture")

    def check(self):
        verify_original_tests(self.root, self.baseline)

    def test_added_feature_schema_test_is_allowed(self):
        (self.root / "tests/test_igel/test_feature_schema.py").write_text("assert 1 == 1\n")
        self.commit()
        self.check()

    def test_unchanged_tests_are_allowed(self):
        self.check()

    def test_original_modified_even_with_added_test_is_rejected(self):
        (self.root / "tests/test_igel/test_feature_schema.py").write_text("assert True\n")
        (self.root / "tests/test_igel/test_igel.py").write_text("assert False\n")
        self.commit()
        with self.assertRaisesRegex(OriginalTestsChanged, "test_igel.py"):
            self.check()

    def test_original_deletion_is_rejected(self):
        (self.root / "tests/test_igel/test_igel.py").unlink()
        self.commit()
        with self.assertRaises(OriginalTestsChanged):
            self.check()

    def test_original_rename_is_rejected(self):
        self.git("mv", "tests/test_igel/test_igel.py", "tests/test_igel/renamed.py")
        self.commit()
        with self.assertRaises(OriginalTestsChanged):
            self.check()

    def test_original_mode_change_is_rejected(self):
        self.git("update-index", "--chmod=+x", "tests/test.sh")
        self.git("commit", "-qm", "mode")
        with self.assertRaises(OriginalTestsChanged):
            self.check()

    def test_original_symlink_replacement_is_rejected(self):
        p = self.root / "tests/test.sh"
        p.unlink()
        p.symlink_to("test_igel/test_igel.py")
        self.commit()
        with self.assertRaises(OriginalTestsChanged):
            self.check()

    def test_invalid_baseline_fails_closed(self):
        with self.assertRaises(subprocess.CalledProcessError):
            verify_original_tests(self.root, "missing-baseline")

    def test_tab_and_newline_paths_are_not_split(self):
        p = self.root / "tests/tab\tnewline\n.py"
        p.write_text("assert True\n")
        self.commit()
        self.baseline = self.git("rev-parse", "HEAD").strip()
        p.write_text("assert False\n")
        self.commit()
        with self.assertRaises(OriginalTestsChanged):
            self.check()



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


class JavaScriptExtensions(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import json,os
        value=os.environ.get('MICROGENTIC_TEST_JS_CHECKER')
        if not value:raise unittest.SkipTest('Explicit pinned JavaScript checker required')
        cls.command=json.loads(value)

    def check(self,old,new):
        import json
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
