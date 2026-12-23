"""The type stub says what the package has, name by name."""

import ast
import inspect
from importlib import resources

import forklite

# Dunder methods the stub has to describe. The rest are Python's own.
DESCRIBED = {"__enter__", "__exit__"}
# What a stub may define that the module does not: names for annotations.
ONLY_IN_THE_STUB = {"Value", "Bindable", "Params", "Policy", "Stats"}


def stub():
    text = (resources.files("forklite") / "__init__.pyi").read_text(encoding="utf-8")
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


def test_every_public_name_is_in_the_stub_and_no_other():
    names = defined(stub().body)
    assert set(forklite.__all__) == set(names) - ONLY_IN_THE_STUB
    assert ONLY_IN_THE_STUB <= set(names)
    assert sorted(forklite.__all__) == forklite.__all__
    for name in forklite.__all__:
        assert hasattr(forklite, name), name


def test_every_class_has_the_members_the_stub_gives_it():
    names = defined(stub().body)
    seen = 0
    for name in forklite.__all__:
        thing = getattr(forklite, name)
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
        assert public(thing) == set(members) - {"__new__"}, name
        for member, member_node in members.items():
            is_property = any(
                isinstance(d, ast.Name) and d.id == "property" for d in member_node.decorator_list
            )
            if member == "__new__":
                assert parameters_of_the_stub(member_node) == parameters_of_the_module(thing), name
                continue
            attribute = inspect.getattr_static(thing, member)
            assert is_property == (not callable(attribute)), f"{name}.{member}"
            if not is_property:
                ours = parameters_of_the_stub(member_node)
                theirs = parameters_of_the_module(getattr(thing, member))
                assert ours == theirs, f"{name}.{member}"
            seen += 1
    assert seen > 30


def test_every_function_takes_what_the_stub_says():
    names = defined(stub().body)
    seen = 0
    for name in forklite.__all__:
        thing = getattr(forklite, name)
        if inspect.isclass(thing) or not callable(thing):
            continue
        assert parameters_of_the_stub(names[name]) == parameters_of_the_module(thing), name
        seen += 1
    assert seen == 3


def test_stats_have_the_keys_the_stub_gives_them():
    fields = set(defined(defined(stub().body)["Stats"].body))
    assert fields == set(forklite.Database().stats())
