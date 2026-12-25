#!/usr/bin/env python3
"""Compare the build steps that Meson and Kaon write for the same project.

    compare.py MESON_BUILD_FOLDER KAON_BUILD_FOLDER

Both must have been set up from the same source folder with the same options. Steps are matched by what they make, and
compared by command, inputs and dependencies. Differences that don't matter are evened out: the kind of slashes, quotes,
response files, and names that only the two programs use themselves.
"""

import re
import sys
from collections import Counter
from pathlib import Path


def read(folder: str, file: str) -> dict:
    root = Path(folder).resolve().as_posix()
    text = (Path(folder) / file).read_text(encoding="utf-8").replace("$\n", "")
    rules: dict = {}
    edges: dict = {}
    current: dict = {}
    top: dict = {}

    def paths(s: str) -> list[str]:
        return [clean(re.sub(r"\$(.)", r"\1", p)) for p in re.findall(r"(?:\$.|[^\s$])+", s)]

    def clean(s: str) -> str:
        s = s.replace("\\", "/").replace(root + "/", "").replace(root, ".")
        s = s.replace("kaon-generated_", "generated_").replace("meson-generated_", "generated_")
        s = re.sub(r"(?<=[^/.\w])\./(?=\w)", "", s)
        while (n := re.sub(r"(?<![\w.])([^/\s\"'=]+)/\.\./", lambda m: "" if m[1] != ".." else m[0], s)) != s:
            s = n
        return re.sub(r"/(?!\.\./)[^/\s\"']+/\.\.(?=/|$)", "", s)

    def expand(s: str, env: dict) -> str:
        def one(m: re.Match) -> str:
            name = m[1] or m[2]
            if name is None:
                return {"^": "\n"}.get(m[3], m[3])
            return env.get(name, top.get(name, ""))

        for _ in range(4):
            if "$" not in s:
                break
            s = re.sub(r"\$(?:\{([\w.-]+)\}|([\w-]+)|(.))", one, s, flags=re.S)
        return s

    for line in text.split("\n"):
        if line.startswith("rule "):
            current = rules[line[5:].strip()] = {}
        elif line.startswith("build "):
            m = re.match(r"build ((?:\$.|[^:$])+): (\S+)(.*)", line)
            assert m, line
            outs, _, extra = m[1].partition(" | ")
            rest, _, order = m[3].partition("||")
            ins, _, deps = rest.partition(" | ")
            if ins.strip().startswith("|"):
                ins, deps = "", ins.strip()[1:]
            current = {}
            edge = (m[2], paths(ins), set(paths(deps)), set(paths(order)), current, outs)
            for o in paths(outs):
                edges[o] = edge
        elif line.startswith(" ") and "=" in line:
            k, _, v = line.strip().partition("=")
            current[k.strip()] = v.strip()
        else:
            current = {}
            if m := re.match(r"(\w+) = (.*)", line):
                top[m[1]] = m[2]

    # Kaon has one step for all generated headers of a target.
    headers = {o: e[1] for o, e in edges.items() if e[0] == "phony" and o.endswith(".p/headers")}
    result = {}
    for out, (rule, ins, deps, order, env, outs) in edges.items():
        if out in headers:
            continue
        order = {f for o in order for f in headers.get(o, [o])}
        r = rules.get(rule, {})
        scope = {**env, "in": " ".join(ins), "out": " ".join(paths(outs))}
        command = expand(r.get("command", ""), scope)
        if "rspfile" in r:
            command = command.replace("@" + expand(r["rspfile"], scope), expand(r["rspfile_content"], scope))
        # Quotes around whole arguments, then what is left.
        args = re.findall(r'(?:"(?:\\.|[^"\\])*"|[^\s"])+', command)
        args = [clean(re.sub(r'(?<!\\)"', "", a).replace('\\"', '"')) for a in args]
        result[out] = (rule, args, ins, deps, order)
    return result


# What only one of the two has, by design.
def skip(out: str) -> bool:
    return bool(re.match(r"(meson-|kaon-|build\.(ninja|shuriken)|PHONY|all$|test$|benchmark|install|uninstall|dist"
                         r"|clean|scan-build|clang-|reconfigure|ctlist|/|\w:/)", out))


def main() -> int:
    a, b = read(sys.argv[1], "build.ninja"), read(sys.argv[2], "build.shuriken")
    a = {k: v for k, v in a.items() if not skip(k)}
    b = {k: v for k, v in b.items() if not skip(k)}
    # Meson puts the whole path in the names of objects if the folders are on different drives: go by the source instead.
    def objects(steps: dict) -> dict:
        return {(o.rsplit("/", 1)[0], s[2][0]): o for o, s in steps.items() if "_COMPILER" in s[0]}

    theirs = objects(b)
    names = {o: theirs[k] for k, o in objects(a).items() if k in theirs}
    names.update({f"{o}.d": f"{k}.d" for o, k in list(names.items())})
    a = {
        names.get(o, o): (r, [names.get(x, x) for x in args], [names.get(x, x) for x in ins], deps, order)
        for o, (r, args, ins, deps, order) in a.items()
    }
    for name, x, y in (("Meson", a, b), ("Kaon", b, a)):
        only = [k for k in x if k not in y]
        print(f"only {name}: {len(only)}", *only[:8], sep="\n    " if only else "")
    kinds: Counter = Counter()
    examples: dict = {}
    same = 0
    for out in a:
        if out not in b:
            continue
        (rule, args, ins, deps, order), (_, args2, ins2, deps2, order2) = a[out], b[out]
        found = []
        if "_LINKER" in rule:
            # Libraries are in a group that is searched until nothing is missing, so repeating one has no effect.
            args, args2 = (list(dict.fromkeys(x)) for x in (args, args2))
        if args != args2:
            missing, extra = Counter(args) - Counter(args2), Counter(args2) - Counter(args)
            first = next((f"{x} / {y}" for x, y in zip(args, args2) if x != y), "")
            detail = [f"-{x}" for x in missing] + [f"+{x}" for x in extra] or ["order: " + first]
            found.append("command: " + " ".join(sorted(detail))[:300])
        if ins != ins2:
            found.append("inputs" + (" order" if sorted(ins) == sorted(ins2) else ""))
        if deps != deps2:
            found.append(f"deps: {' '.join(['-' + d for d in deps - deps2] + ['+' + d for d in deps2 - deps])[:300]}")
        if order != order2:
            found.append(f"order-only: -{len(order - order2)} +{len(order2 - order)}")
        same += not found
        for f in found:
            kinds[(re.sub(r"_RSP$", "", rule), f)] += 1
            examples.setdefault((re.sub(r"_RSP$", "", rule), f), out)
    print(f"{len(a)} steps of Meson, {same} are the same in Kaon")
    for (rule, f), n in kinds.most_common(25):
        print(f"{n:5} {rule}: {f}\n        e.g. {examples[(rule, f)]}")
    return int(bool(kinds) or a.keys() != b.keys())


if __name__ == "__main__":
    sys.exit(main())
