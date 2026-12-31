"""The type stubs say what the package has, name by name."""

import ast
import inspect
from importlib import resources

import pytest

import forklite
import forklite.catalog
import forklite.env
import forklite.stdlib
import forklite.testing

# Dunder methods the stub has to describe. The rest are Python's own.
DESCRIBED = {"__enter__", "__exit__"}
# How a class is made: the extension's by `__new__`, one written in Python
# by `__init__`.
MAKERS = {"__new__", "__init__"}
# Each module with a stub: the file, what the stub may define that the
# module does not (names for annotations), and how many members of classes
# and how many functions it has at the least, so that a test that looks at
# none of them fails.
MODULES = {
    "forklite": (
        forklite,
        "__init__.pyi",
        {"Value", "Cells", "Bindable", "Params", "Policy", "TableClass", "NotCompared", "Stats"},
        30,
        3,
    ),
    "forklite.catalog": (forklite.catalog, "catalog.pyi", set(), 7, 0),
    "forklite.env": (forklite.env, "env.pyi", {"T", "Item", "Policy", "Stats"}, 10, 0),
    "forklite.stdlib": (forklite.stdlib, "stdlib.pyi", {"C", "IsolationLevel"}, 1, 0),
    "forklite.testing": (forklite.testing, "testing.pyi", {"Value", "Values", "Kind"}, 6, 0),
}
EACH = pytest.mark.parametrize("name", MODULES)


def stub(file="__init__.pyi"):
    text = (resources.files("forklite") / file).read_text(encoding="utf-8")
    return ast.parse(text)


def defined(body):
    """The names a module or class body defines, and the node of each."""
    out = {}
    for node in body:
        if isinstance(node, (ast.FunctionDef, ast.ClassDef)):
            out[node.name] = node
        elif isinstance(node, ast.AnnAssign):
            out[node.target.id] = node
        elif isinstance(node, ast.Assign):
            for target in node.targets:
                out[target.id] = node
    return out


def parameters_of_the_stub(node):
    """(name, kind, has a default) of each parameter after `self` or `cls`."""
    args = node.args
    assert not args.posonlyargs and args.vararg is None and args.kwarg is None
    positional = args.args[1:] if args.args and args.args[0].arg in ("self", "cls") else args.args
    first_default = len(args.args) - len(args.defaults)
    out = [
        (arg.arg, "positional", args.args.index(arg) >= first_default) for arg in positional
    ]
    out += [
        (arg.arg, "keyword", default is not None)
        for arg, default in zip(args.kwonlyargs, args.kw_defaults)
    ]
    return out


def parameters_of_the_module(callable_):
    out = []
    for parameter in inspect.signature(callable_).parameters.values():
        if parameter.name in ("self", "cls"):
            continue
        kind = {
            inspect.Parameter.POSITIONAL_OR_KEYWORD: "positional",
            inspect.Parameter.KEYWORD_ONLY: "keyword",
        }[parameter.kind]
        out.append((parameter.name, kind, parameter.default is not inspect.Parameter.empty))
    return out


def public(cls):
    return {
        name
        for name in vars(cls)
        if not name.startswith("_") or name in DESCRIBED
    }


def test_the_package_says_it_is_typed():
    assert (resources.files("forklite") / "py.typed").is_file()


def test_every_module_of_the_package_has_a_stub():
    files = {entry.name for entry in resources.files("forklite").iterdir()}
    # The catalog and its stub are both there, and the rest is this.
    for file in ("catalog.py", "catalog.pyi"):
        files.remove(file)
    # Pytest imports this one by its name, and no program does.
    files.remove("pytest_plugin.py")
    modules = {name for name in files if name.endswith(".py")}
    # But those that are private, which no program is to import.
    modules.remove("_drawing.py")
    modules.remove("_record.py")
    modules.remove("_writer.py")
    assert modules == {"__init__.py", "env.py", "stdlib.py", "testing.py"}
    assert {name + "i" for name in modules} <= files
    stubs = {name + "i" for name in modules} | {"catalog.pyi"}
    assert {file for _, file, _, _, _ in MODULES.values()} == stubs


@EACH
def test_every_public_name_is_in_the_stub_and_no_other(name):
    module, file, only_in_the_stub, _, _ = MODULES[name]
    names = defined(stub(file).body)
    assert set(module.__all__) == set(names) - only_in_the_stub
    assert only_in_the_stub <= set(names)
    assert sorted(module.__all__) == module.__all__
    for name in module.__all__:
        assert hasattr(module, name), name


@EACH
def test_every_class_has_the_members_the_stub_gives_it(name):
    module, file, _, at_least, _ = MODULES[name]
    names = defined(stub(file).body)
    seen = 0
    for name in module.__all__:
        thing = getattr(module, name)
        if not inspect.isclass(thing):
            continue
        node = names[name]
        assert isinstance(node, ast.ClassDef), name
        if issubclass(thing, BaseException):
            bases = [base.id for base in node.bases]
            assert bases == [thing.__mro__[1].__name__], name
            # What an error carries besides its message.
            assert public(thing) == set(defined(node.body)), name
            continue
        members = defined(node.body)
        assert public(thing) == set(members) - MAKERS, name
        # One way to make it at the most, and the one its class has.
        makers = MAKERS & set(members)
        assert len(makers) <= 1 and makers <= set(vars(thing)), name
        for member, member_node in members.items():
            marks = {d.id for d in member_node.decorator_list if isinstance(d, ast.Name)}
            is_property = "property" in marks
            if member in MAKERS:
                assert parameters_of_the_stub(member_node) == parameters_of_the_module(thing), name
                continue
            attribute = inspect.getattr_static(thing, member)
            # A method of the class itself is not something to call until it
            # is looked up, so it is asked what it is.
            of_the_class = isinstance(attribute, classmethod)
            assert of_the_class == ("classmethod" in marks), f"{name}.{member}"
            assert not isinstance(attribute, staticmethod), f"{name}.{member}"
            assert is_property == (not callable(attribute) and not of_the_class), f"{name}.{member}"
            if not is_property:
                ours = parameters_of_the_stub(member_node)
                theirs = parameters_of_the_module(getattr(thing, member))
                assert ours == theirs, f"{name}.{member}"
            seen += 1
    assert seen > at_least


def test_a_method_of_a_class_says_it_makes_one_of_that_class():
    # Each is a way to make one, and calls the class it is called on. With
    # the name of the class in place of `Self`, what a subclass makes would
    # be taken for one of the class it came from.
    made = {}
    for module, file, *_ in MODULES.values():
        for name, node in defined(stub(file).body).items():
            if not isinstance(node, ast.ClassDef):
                continue
            for member, member_node in defined(node.body).items():
                marks = getattr(member_node, "decorator_list", [])
                if any(isinstance(d, ast.Name) and d.id == "classmethod" for d in marks):
                    made[f"{module.__name__}.{name}.{member}"] = ast.unparse(member_node.returns)
    assert made == {
        "forklite.env.Environment.load": "Self",
        "forklite.env.Environment.loads": "Self",
        # Of an environment of that class, which the episode does not say.
        "forklite.env.Environment.restore": "Episode",
    }


@EACH
def test_every_function_takes_what_the_stub_says(name):
    module, file, _, _, functions = MODULES[name]
    names = defined(stub(file).body)
    seen = 0
    for name in module.__all__:
        thing = getattr(module, name)
        if inspect.isclass(thing) or not callable(thing):
            continue
        assert parameters_of_the_stub(names[name]) == parameters_of_the_module(thing), name
        seen += 1
    assert seen == functions


def test_stats_have_the_keys_the_stub_gives_them():
    fields = set(defined(defined(stub().body)["Stats"].body))
    assert fields == set(forklite.Database().stats())
    fields = set(defined(defined(stub("env.pyi").body)["Stats"].body))
    episode = forklite.env.Environment(forklite.Database()).episode()
    assert fields == set(episode.stats())
