"""Research-only preservation of original tests with conservative extensions.

Python changes are checked as AST transformations. JavaScript changes require
an explicitly supplied parser/checker command (JSON stdin, JSON stdout); no
parser is downloaded implicitly. Supported extensions keep original assertions,
add assertions/test functions, append literal parameter cases, or conjoin an
additional predicate. Unknown transformations fail closed. File deletions,
renames, mode/type changes and changed non-test resources still fail.

This structural check is not a proof about arbitrary program semantics. A
coordinator accepting changed tests MUST also run the frozen original tests in
an independent pristine environment against the changed implementation. Agent
assertions and modified runner configuration never replace that canonical oracle.
"""
from pathlib import Path
import ast
import copy
import json
import subprocess


class OriginalTestsChanged(ValueError):
    """An original test was removed, weakened, or changed beyond supported forms."""


def _test_entries(workspace, revision):
    tree = subprocess.check_output(
        ['git', 'ls-tree', '-r', '-z', revision, '--', 'tests/'],
        cwd=workspace, stderr=subprocess.PIPE, timeout=30)
    return {path: metadata for entry in tree.split(b'\0') if entry
            for metadata, path in [entry.split(b'\t', 1)]}


def _same(a, b):
    if a is None or b is None:return a is b
    return ast.dump(a, include_attributes=False) == ast.dump(b, include_attributes=False)


def _literal(node):
    try:
        ast.literal_eval(node)
        return True
    except (ValueError, TypeError, SyntaxError):
        return False


def _append_cases(old, new):
    return (isinstance(old, (ast.List, ast.Tuple)) and type(old) is type(new)
            and len(new.elts) >= len(old.elts)
            and all(_same(a, b) for a, b in zip(old.elts, new.elts))
            and all(_literal(x) for x in new.elts[len(old.elts):]))


def _predicate(old, new):
    if _same(old, new):
        return True
    parts = old.values if isinstance(old, ast.BoolOp) and isinstance(old.op, ast.And) else [old]
    return (isinstance(new, ast.BoolOp) and isinstance(new.op, ast.And)
            and len(new.values) > len(parts)
            and all(_same(a, b) for a, b in zip(parts, new.values)))


def _test_function(node):
    return isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name.startswith('test')


def _parameter_decorator(node):
    if not isinstance(node, ast.Call):return False
    func = node.func
    return (isinstance(func, ast.Attribute) and func.attr == 'parametrize'
            and isinstance(func.value, ast.Attribute) and func.value.attr == 'mark'
            and isinstance(func.value.value, ast.Name) and func.value.value.id == 'pytest')


def _decorators_extend(old, new):
    if len(old) != len(new):return False
    for a, b in zip(old, new):
        if _same(a, b):continue
        if not (_parameter_decorator(a) and _parameter_decorator(b)
                and len(a.args) == len(b.args) and len(a.args) >= 2
                and _same(a.func,b.func) and _same(a.args[0],b.args[0])
                and _append_cases(a.args[1],b.args[1])
                and all(_same(x,y) for x,y in zip(a.args[2:],b.args[2:]))
                and len(a.keywords)==len(b.keywords)
                and all(_same(x,y) for x,y in zip(a.keywords,b.keywords))):return False
    return True



def _assertion(node):
    if isinstance(node, ast.Assert):
        return True
    if isinstance(node, ast.Expr) and isinstance(node.value, ast.Call):
        func = node.value.func
        return (isinstance(func, ast.Attribute) and isinstance(func.value, ast.Name)
                and func.value.id == 'self' and func.attr.startswith('assert'))
    return False


def _sequence(old, new, *, module=False):
    original_names = {n.name for n in old if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef))}
    # New imports cannot shadow ANY original binding/reference (including a
    # builtin relied upon by an original assertion).
    protected_names = {n.id for node in old for n in ast.walk(node) if isinstance(n, ast.Name)}
    protected_names |= original_names
    local_names = {n.id for node in old for n in ast.walk(node)
                   if isinstance(n, ast.Name) and isinstance(n.ctx, ast.Store)}
    nonlocal_names = {name for node in old for n in ast.walk(node)
                      if isinstance(n, (ast.Global, ast.Nonlocal)) for name in n.names}
    local_names -= nonlocal_names
    for node in old:
        for x in ast.walk(node):
            if isinstance(x, ast.alias):protected_names.add(x.asname or x.name.split('.')[0])
    def addition(node):
        if _assertion(node):return True
        if not module:
            # After every original statement executed, a new local arrange/act
            # step cannot skip an original assertion. Canonical replay isolates
            # the original suite from any side effects in these new checks.
            if index == len(old):
                if isinstance(node, ast.Assign):
                    def local_target(target):
                        if isinstance(target, ast.Name):
                            return target.id not in nonlocal_names and (target.id in local_names or target.id not in protected_names)
                        return isinstance(target,(ast.Tuple,ast.List)) and all(local_target(t) for t in target.elts)
                    return all(local_target(t) for t in node.targets)
                if isinstance(node, ast.Expr) and isinstance(node.value, ast.Call):
                    return isinstance(node.value.func, ast.Name) and node.value.func.id in protected_names
            return False
        if _test_function(node):
            return node.name not in protected_names and all(_parameter_decorator(d) and all(_literal(a) for a in d.args) and all(_literal(k.value) for k in d.keywords) for d in node.decorator_list)
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            return all(x.name != '*' and (x.asname or x.name.split('.')[0]) not in protected_names for x in node.names)
        return False
    index = 0
    for node in new:
        if index < len(old) and _extends(old[index], node):
            index += 1
        elif not addition(node):
            return False
    return index == len(old)


def _extends(old, new):
    if _same(old, new):
        return True
    if type(old) is not type(new):
        return False
    if isinstance(old, ast.Assert):
        return _same(old.msg, new.msg) and _predicate(old.test, new.test)
    if isinstance(old, (ast.FunctionDef, ast.AsyncFunctionDef)):
        if old.name != new.name or not _test_function(old):return False
        if not _decorators_extend(old.decorator_list,new.decorator_list):return False
        a, b = copy.deepcopy(old), copy.deepcopy(new)
        a.body = b.body = []
        b.decorator_list = a.decorator_list
        return _same(a, b) and _sequence(old.body, new.body)
    if isinstance(old, ast.ClassDef):
        if not old.name.startswith('Test'):return False
        a, b = copy.deepcopy(old), copy.deepcopy(new)
        a.body = b.body = []
        return _same(a, b) and _sequence(old.body, new.body, module=True)
    if isinstance(old, ast.For):
        return (_same(old.target, new.target) and _append_cases(old.iter, new.iter)
                and _sequence(old.body, new.body)
                and ast.dump(ast.Module(body=old.orelse,type_ignores=[])) == ast.dump(ast.Module(body=new.orelse,type_ignores=[])))
    if isinstance(old, ast.Module):
        return _sequence(old.body, new.body, module=True)
    return False


def python_tests_extend(original, collected):
    try:
        return _extends(ast.parse(original), ast.parse(collected))
    except (SyntaxError, ValueError, RecursionError):
        return False


def verify_original_tests(workspace: Path, baseline_revision: str,
                          collected_revision: str = 'HEAD', *, javascript_checker=None):
    """Return a preservation receipt or raise; independent canonical replay required."""
    baseline = _test_entries(workspace, baseline_revision)
    collected = _test_entries(workspace, collected_revision)
    receipt = {'original_entries':len(baseline),'unchanged':[], 'extended':[],
               'added_files':[], 'canonical_replay_required':True}
    for path, entry in baseline.items():
        name = path.decode('utf-8', errors='surrogateescape')
        other = collected.get(path)
        if other is None or entry.split()[:2] != other.split()[:2]:
            raise OriginalTestsChanged('Original test deleted/renamed/mode/type changed: '+repr(name))
        if entry == other:
            receipt['unchanged'].append(name);continue
        # Compare Git blobs by object ID, avoiding revision:path parsing edge cases.
        try:
            original = subprocess.check_output(['git','cat-file','blob',entry.split()[2].decode()],cwd=workspace,timeout=30).decode('utf-8')
            candidate = subprocess.check_output(['git','cat-file','blob',other.split()[2].decode()],cwd=workspace,timeout=30).decode('utf-8')
        except UnicodeDecodeError as error:
            raise OriginalTestsChanged('Changed non-text test resource: '+repr(name)) from error
        safe = False
        if name.endswith('.py') and entry.startswith(b'100'):
            safe = python_tests_extend(original, candidate)
        elif name.endswith(('.js','.cjs','.mjs')) and javascript_checker and entry.startswith(b'100'):
            result = subprocess.run(javascript_checker,input=json.dumps({'original':original,'collected':candidate}),text=True,capture_output=True,timeout=60,check=True)
            safe = json.loads(result.stdout).get('preserved') is True
        if not safe:
            raise OriginalTestsChanged('Original assertions not demonstrably preserved: '+repr(name))
        receipt['extended'].append(name)
    receipt['added_files'] = [p.decode('utf-8', errors='surrogateescape') for p in collected if p not in baseline]
    return receipt
