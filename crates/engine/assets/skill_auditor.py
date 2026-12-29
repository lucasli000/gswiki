# [修改内容→影响范围→验证方式]
# 纯 AST 静态审计器：仅标准库 ast/json/sys，在 python3 -I -S 下运行。
# 最后一行 stdout 固定输出 JSON {"ok": bool, "error": str|None}，按结果设置退出码。
import ast
import json
import sys

ALLOWED_IMPORTS = frozenset({"math", "json"})
DANGEROUS_BUILTINS = frozenset({
    "open",
    "eval",
    "exec",
    "compile",
    "__import__",
    "getattr",
    "setattr",
    "delattr",
    "globals",
    "locals",
    "vars",
    "input",
    "breakpoint",
    "exit",
    "quit",
    "memoryview",
    "super",
})


class AuditViolation(Exception):
    pass


def _is_bad_name(name):
    return name.startswith("__") or name in DANGEROUS_BUILTINS


def _is_simple_const(node):
    if isinstance(node, ast.Constant):
        return True
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.UAdd, ast.USub)):
        return isinstance(node.operand, ast.Constant)
    if isinstance(node, (ast.Tuple, ast.List, ast.Set)):
        return all(_is_simple_const(elt) for elt in node.elts)
    if isinstance(node, ast.Dict):
        for key in node.keys:
            if key is None or not _is_simple_const(key):
                return False
        return all(_is_simple_const(val) for val in node.values)
    return False


def _check_function_def(node):
    if node.decorator_list:
        raise AuditViolation("decorators are not allowed")
    if _is_bad_name(node.name) or node.name.startswith("_"):
        raise AuditViolation("function name not allowed: " + node.name)
    args = node.args
    all_args = list(args.posonlyargs) + list(args.args) + list(args.kwonlyargs)
    for arg in all_args:
        if _is_bad_name(arg.arg):
            raise AuditViolation("argument name not allowed: " + arg.arg)


def _check_import(node):
    for alias in node.names:
        root = alias.name.split(".")[0]
        if alias.name not in ALLOWED_IMPORTS or root not in ALLOWED_IMPORTS:
            raise AuditViolation("import not allowed: " + alias.name)
        if alias.asname is not None and alias.asname.startswith("_"):
            raise AuditViolation("import alias not allowed: " + alias.asname)


def _check_import_from(node):
    if node.level != 0 or node.module not in ALLOWED_IMPORTS:
        raise AuditViolation("import from not allowed: " + str(node.module))
    for alias in node.names:
        if alias.name.startswith("_") or alias.name in DANGEROUS_BUILTINS:
            raise AuditViolation("imported name not allowed: " + alias.name)
        if alias.asname is not None and alias.asname.startswith("_"):
            raise AuditViolation("import alias not allowed: " + alias.asname)


def audit(tree):
    solve_defs = []
    for stmt in tree.body:
        if isinstance(stmt, (ast.Import,)):
            _check_import(stmt)
        elif isinstance(stmt, ast.ImportFrom):
            _check_import_from(stmt)
        elif isinstance(stmt, ast.FunctionDef):
            _check_function_def(stmt)
            if stmt.name == "solve":
                solve_defs.append(stmt)
        elif isinstance(stmt, ast.Pass):
            continue
        elif isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Constant):
            continue
        elif isinstance(stmt, ast.Assign):
            for target in stmt.targets:
                if not isinstance(target, ast.Name) or _is_bad_name(target.id):
                    raise AuditViolation("top-level assignment target not allowed")
            if not _is_simple_const(stmt.value):
                raise AuditViolation("top-level assignment must be a simple constant")
        elif isinstance(stmt, ast.AnnAssign):
            if not isinstance(stmt.target, ast.Name) or _is_bad_name(stmt.target.id):
                raise AuditViolation("top-level annotated assignment target not allowed")
            if stmt.value is not None and not _is_simple_const(stmt.value):
                raise AuditViolation("top-level assignment must be a simple constant")
        else:
            raise AuditViolation(
                "top-level statement not allowed: " + type(stmt).__name__
            )

    if not solve_defs:
        raise AuditViolation("missing required top-level function solve(params)")
    for fn in solve_defs:
        args = fn.args
        positional = list(args.posonlyargs) + list(args.args)
        if len(positional) != 1 or positional[0].arg != "params":
            raise AuditViolation("solve must have exactly one parameter named params")
        if args.vararg is not None or args.kwarg is not None or args.kwonlyargs:
            raise AuditViolation("solve must not use *args, **kwargs or keyword-only params")

    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            raise AuditViolation("ClassDef is forbidden")
        if isinstance(node, (ast.Global, ast.Nonlocal)):
            raise AuditViolation("global/nonlocal are forbidden")
        if isinstance(node, (ast.AsyncFunctionDef, ast.AsyncFor, ast.AsyncWith, ast.Await)):
            raise AuditViolation("async constructs are forbidden")
        if isinstance(node, (ast.Yield, ast.YieldFrom)):
            raise AuditViolation("yield is forbidden")
        if isinstance(node, ast.Attribute):
            if node.attr.startswith("_"):
                raise AuditViolation("private/dunder attribute forbidden: " + node.attr)
        elif isinstance(node, ast.Name):
            if node.id.startswith("__"):
                raise AuditViolation("dunder name forbidden: " + node.id)
            if node.id in DANGEROUS_BUILTINS:
                raise AuditViolation("dangerous builtin forbidden: " + node.id)
        elif isinstance(node, ast.arg):
            if _is_bad_name(node.arg):
                raise AuditViolation("argument name forbidden: " + node.arg)
        elif isinstance(node, ast.Import):
            _check_import(node)
        elif isinstance(node, ast.ImportFrom):
            _check_import_from(node)
        elif isinstance(node, ast.FunctionDef):
            _check_function_def(node)
        elif isinstance(node, ast.ExceptHandler):
            if node.name is not None and _is_bad_name(node.name):
                raise AuditViolation("exception handler name forbidden")


def main():
    if len(sys.argv) != 2:
        sys.stdout.write(json.dumps({"ok": False, "error": "expected source path argument"}) + "\n")
        return 1
    src_path = sys.argv[1]
    try:
        with open(src_path, "r", encoding="utf-8") as handle:
            source = handle.read()
        if len(source) > 512 * 1024:
            raise AuditViolation("source exceeds 512 KiB limit")
        tree = ast.parse(source, filename=src_path)
        audit(tree)
    except SyntaxError as exc:
        sys.stdout.write(json.dumps({"ok": False, "error": "SyntaxError: " + str(exc)}) + "\n")
        return 1
    except AuditViolation as exc:
        sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
        return 1
    except Exception as exc:
        sys.stdout.write(
            json.dumps({"ok": False, "error": type(exc).__name__ + ": " + str(exc)}) + "\n"
        )
        return 1
    sys.stdout.write(json.dumps({"ok": True, "error": None}) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
