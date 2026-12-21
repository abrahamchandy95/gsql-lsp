#!/usr/bin/env python3
"""Turns the syntax of the TigerGraph documentation into statements and parses them.

    scripts/docs_templates.py [--version 4.3] [--report differences.json] [--refresh]
    scripts/docs_templates.py --test

The documentation gives the syntax of a statement in two ways: as a template
(`CREATE ROLE <role_name> (, <role_name>)* [ON GRAPH <graph_name>]`) and, in
the language reference, as productions of a formal syntax
(`whereClause := WHERE condition`). Neither is GSQL source, so
scripts/docs_examples.py cannot judge them. This script writes statements from
them instead: one that is as short as the syntax allows, then one for every
optional part, every alternative and every repetition, each changed alone. A
placeholder is filled by what its name tells (`<graph_name>` becomes `g1`), a
name of the formal syntax by the shortest statement of its production.

Every statement is parsed with the tree-sitter grammar: as it is, and inside
a query, a loading job and the other forms that a part of a statement can
stand in. A production that other productions use is judged inside the whole
statements that use it (`_>` is nothing on its own, and an edge in
`FROM a -(_>)- b`).

A difference is a template or a production of which no statement parses, or a
part of one that never parses although the rest does. Every one that is known
is listed with its reason in scripts/docs_templates_known.json: as a gap of
the grammar, a mistake of the page, or a misreading of this check. The script
fails when it finds a difference that is not listed there, or no longer finds
one that is.

Reads the pages that scripts/docs_examples.py caches under target/docs-examples
(they are downloaded when missing) and needs the tree-sitter CLI. `--test`
runs the built-in assertions; it needs neither.
"""

import argparse
import collections
import json
import re
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import docs_examples as docs  # noqa: E402

ROOT = docs.ROOT
KNOWN = ROOT / "scripts" / "docs_templates_known.json"
# What a known difference is, as the list of them tells it.
KINDS = {
    "gap": "the grammar does not parse what the pages describe",
    "docs": "the page is wrong or loose",
    "check": "this check reads the page wrong",
}

# ---------------------------------------------------------------------------
# The syntax tree of a template or of a production.


class Node:
    """A part of the syntax: `kind` is lit (text as it is typed), ref (a
    placeholder, or the name of a production), seq, opt, rep (repeated at
    least `least` times) or alt."""

    def __init__(self, kind, text="", items=(), least=0):
        self.kind, self.text, self.items = kind, text, list(items)
        self.least = least
        self.parent, self.slot = None, 0
        # Words meant for the reader (`[zero or more LOAD statements;]`).
        self.prose = False
        # Set on a production whose brackets do not match.
        self.damaged = False
        for slot, item in enumerate(self.items):
            item.parent, item.slot = self, slot

    def walk(self):
        yield self
        for item in self.items:
            yield from item.walk()


def show(node):
    """The node in one notation, for reports and for the list of what is known."""
    if node.kind == "lit":
        return node.text
    if node.kind == "ref":
        return f"<{node.text}>"
    inner = " ".join(show(item) for item in node.items)
    if node.kind == "seq":
        return inner
    if node.kind == "opt":
        return f"[{inner}]"
    if node.kind == "rep":
        return f"({inner}){'+' if node.least else '*'}"
    return "(" + " | ".join(show(item) for item in node.items) + ")"


def points(tree, skip=lambda node: False):
    """The places where a statement can differ: (node, state, what it is).
    The state of an optional part is 1 (there) or 0; of a repetition the
    number of times; of alternatives the one that is taken. `skip` tells
    the parts that cannot be written."""
    found = []
    for node in tree.walk():
        if hidden(node, skip):
            continue
        if node.kind == "opt" and not skip(node.items[0]):
            found.append((node, 1, f"with {show(node)}"))
            # (`[VERTEX|EDGE]` is often a choice that has to be made.)
            if not only_alternatives(node):
                found.append((node, 0, f"without {show(node)}"))
        elif node.kind == "rep" and not skip(node.items[0]):
            for count in range(node.least, node.least + 3):
                found.append((node, count, f"with {show(node)} {times(count)}"))
        elif node.kind == "alt":
            for index, option in enumerate(node.items):
                if not skip(option):
                    found.append((node, index, f"with {show(option)} of {show(node)}"))
    return found


def hidden(node, skip):
    """Whether a part is never written: it is words for the reader, or it
    stands inside a part that cannot be written."""
    if node.prose:
        return True
    inner = node
    for outer in ancestors(node):
        if outer.prose or (outer.kind in ("opt", "rep", "alt") and skip(inner)):
            return True
        inner = outer
    return False


def needs(node, bad):
    """Whether every statement of a part has a name of which `bad` tells:
    not one that is only in an optional part of it, or in one of its
    alternatives."""
    if node.kind == "ref":
        return bad(node.text)
    if node.kind == "seq":
        return any(needs(item, bad) for item in node.items)
    if node.kind == "rep":
        return bool(node.least) and needs(node.items[0], bad)
    if node.kind == "alt":
        return all(needs(item, bad) for item in node.items)
    return False


def only_alternatives(node):
    inner = node.items[0]
    while inner.kind == "seq" and len(inner.items) == 1:
        inner = inner.items[0]
    return inner.kind == "alt"


def taken(node, states):
    """Whether the statement for `states` goes through `node`."""
    inner = node
    for outer in ancestors(node):
        state = states.get(id(outer), default_state(outer))
        if (outer.kind in ("opt", "rep") and not state) or (outer.kind == "alt" and state != inner.slot):
            return False
        inner = outer
    return True


def times(count):
    return {0: "left out", 1: "once", 2: "twice"}.get(count, f"{count} times")


def ancestors(node):
    while node.parent is not None:
        node = node.parent
        yield node


def default_state(node):
    return node.least if node.kind == "rep" else 0


def smallest(tree):
    """The states that give the shortest statement."""
    return {id(node): default_state(node) for node in tree.walk()}


def largest(tree):
    """Every optional part there, every repetition at least once."""
    states = smallest(tree)
    for node in tree.walk():
        if not node.prose and node.kind in ("opt", "rep"):
            states[id(node)] = max(1, node.least)
    return states


def chosen(tree):
    """The shortest statement in which every choice in brackets is made
    (`IN [GLOBAL | GRAPH <name>]`)."""
    states = smallest(tree)
    for node in tree.walk():
        if node.kind == "opt" and not node.prose and only_alternatives(node) and taken(node, states):
            states[id(node)] = 1
    return states


def changed(states, node, state):
    """`states` with one place changed, and with what is around it there:
    a part inside an optional one cannot be without it."""
    states = dict(states)
    states[id(node)] = state
    inner = node
    for outer in ancestors(node):
        if outer.kind == "opt":
            states[id(outer)] = 1
        elif outer.kind == "rep":
            states[id(outer)] = max(1, states.get(id(outer), outer.least))
        elif outer.kind == "alt":
            states[id(outer)] = inner.slot
        inner = outer
    return states


def tokens(node, states, fill, at=None, there=()):
    """The words and signs of the statement for these states. `fill` gives
    those of a placeholder; the node `at` is replaced by `there`."""
    if node is at:
        return list(there)
    if node.kind == "lit":
        return [node.text]
    if node.kind == "ref":
        return list(fill(node.text))
    state = states.get(id(node), default_state(node))
    if node.kind == "seq":
        return [token for item in node.items for token in tokens(item, states, fill, at, there)]
    if node.kind == "opt":
        return tokens(node.items[0], states, fill, at, there) if state else []
    if node.kind == "rep":
        return [token for _ in range(state) for token in tokens(node.items[0], states, fill, at, there)]
    return tokens(node.items[state], states, fill, at, there)


def text_of(parts):
    """The words and signs as text, with a space between two unless one of
    them belongs against the other (`@@name`, `f(x, y)`)."""
    out = ""
    for text in parts:
        if text == ";" and out.endswith(";"):
            # (The formal syntax ends a statement here and there twice.)
            continue
        tight = out.endswith(("@", "$", ".", "(")) or text in (",", ";", ")", ".")
        out += text if not out or tight else " " + text
    return out


def mentions(node, names):
    return any(inner.kind == "ref" and inner.text in names for inner in node.walk())


# ---------------------------------------------------------------------------
# Reading the two notations.

WORD = r"[A-Za-z_][A-Za-z_0-9]*(?:-[A-Z]+)*"
TOKEN = re.compile(
    r"""(?P<space>\s+)
      | (?P<quoted>\"\"\".*?\"\"\"|"[^"\n]*"|'[^'\n]*')
      | (?P<dots>\.\.\.|…)
      | (?P<placeholder><[A-Za-z_][A-Za-z_0-9 ()\-]*>)
      | (?P<flag>-{1,2}[A-Za-z_][A-Za-z_0-9]*)
      | (?P<number>\d+(?:\.\d+)?)
      | (?P<word>%s)
      | (?P<other>.)"""
    % WORD,
    re.X | re.S,
)
# What `Reader.peek` gives past the last token.
END = ("end", "", False)
# Words that make `<INT a>` type arguments and not a placeholder.
TYPES = re.compile(r"\b(INT|UINT|FLOAT|DOUBLE|STRING|BOOL|DATETIME|VERTEX|EDGE|JSONOBJECT|JSONARRAY)\b")


def scan(text):
    """(kind, text, glued) of each token; `glued` when nothing separates it
    from the one before."""
    text = text.replace("“", '"').replace("”", '"').replace("’", "'").replace("`", " ")
    found, glued = [], False
    for match in TOKEN.finditer(text):
        kind = match.lastgroup
        if kind == "space":
            glued = False
            continue
        found.append((kind, match.group(), glued and bool(found)))
        glued = True
    # `SET<INT>` and `TUPLE <INT a>` open type arguments, no placeholder:
    # the pattern cannot tell, so such a token is taken apart.
    out = []
    for kind, value, glue in found:
        if kind == "placeholder" and (type_arguments(value) or (glue and out and out[-1][0] == "word")):
            out.append(("other", "<", glue))
            out.extend(scan(value[1:-1]))
            out.append(("other", ">", True))
        else:
            out.append((kind, value, glue))
    return out


def type_arguments(value):
    return " " in value[1:-1].strip() and bool(TYPES.search(value))


class Reader:
    """Reads a sequence of tokens into a tree. `formal`: the productions of
    the language reference, where parentheses and brackets only group and
    every sign that is typed is quoted. Else a template, where they may be
    typed."""

    def __init__(self, found, formal, parts=False):
        self.found, self.at, self.formal = found, 0, formal
        # Whether a `|` outside brackets parts all that is around it, as
        # it does in the formal syntax.
        self.parts = formal or parts
        self.damaged = False
        # How many parentheses are open that the formal syntax meant typed.
        self.typed = 0

    def peek(self, ahead=0):
        index = self.at + ahead
        return self.found[index] if index < len(self.found) else END

    def take(self):
        token = self.peek()
        self.at += 1
        return token

    def tree(self):
        return self.choice(closing=None, top=True)

    def choice(self, closing, top):
        """Sequences separated by `|`, up to the closing sign."""
        options, sequence = [], []
        while True:
            kind, value, _ = self.peek()
            closes = closing and value == closing and kind == "other" and not (value == ")" and self.typed)
            if kind == "end" or closes:
                self.damaged = self.damaged or bool(closing and kind == "end")
                break
            if kind == "other" and value == "|":
                self.take()
                if not self.formal and closing and not sequence and not options:
                    # `(| FROM a, TO b)*`: typed, like the comma of `(, a)*`.
                    sequence.append(Node("lit", "|"))
                    continue
                if self.joins_two(sequence, top):
                    # (`VERTEX|EDGE name`: the two words, not the two halves.)
                    following = self.item()
                    if following is not None:
                        sequence[-1] = joined(sequence[-1], following)
                    continue
                options.append(sequence)
                sequence = []
                continue
            item = self.item()
            if item is not None:
                sequence.append(item)
        options.append(sequence)
        if len(options) == 1:
            return Node("seq", items=sequence)
        if self.formal and any(unbalanced(option) for option in options):
            # `"(" a | b ")"`: the choice was meant between the two names.
            sequence = options[0]
            for option in options[1:]:
                if sequence and option:
                    sequence = sequence[:-1] + [joined(sequence[-1], option[0])] + option[1:]
                else:
                    sequence = sequence + option
            return Node("seq", items=sequence)
        return Node("alt", items=[Node("seq", items=option) for option in options])

    def joins_two(self, sequence, top):
        if not sequence:
            return False
        if self.formal:
            # Only `DIRECTED|UNDIRECTED`, written as in a template.
            before, bar, after = self.found[self.at - 2], self.found[self.at - 1], self.peek()
            return before[0] == "word" and after[0] == "word" and bar[2] and after[2]
        if top and not self.parts:
            return True
        # Inside brackets a `|` parts everything, unless it stands between
        # two values (`STATS="none"|"outdegree_by_edgetype"`).
        return is_value(sequence[-1]) and self.peek()[0] == "quoted"

    def item(self):
        node = self.primary()
        while node is not None:
            kind, value, glued = self.peek()
            if kind != "other" or value not in ("*", "+", "?"):
                break
            if not self.formal and (node.kind in ("lit", "ref") or not glued):
                # (A `*` that is typed: `SELECT *`, `(*)`.)
                break
            self.take()
            inner = node.items[0] if node.kind == "opt" else node
            node = Node("opt", items=[inner]) if value == "?" else Node("rep", items=[inner], least=int(value == "+"))
        return node

    def primary(self):
        kind, value, _ = self.take()
        if kind == "end":
            return None
        if kind == "quoted":
            inner = value[1:-1].strip()
            sign = self.formal or (inner and not re.search(r"[A-Za-z0-9/\\$ ]", inner))
            if sign and not value.startswith('"""'):
                # A sign that is typed: `"("`.
                return Node("lit", inner or value[1:-1])
            return Node("lit", value)
        if kind == "placeholder":
            return Node("ref", value[1:-1].strip())
        if kind == "dots":
            return None
        if kind in ("flag", "number"):
            return Node("lit", value)
        if kind == "word":
            if self.formal:
                return Node("lit" if value.isupper() and value not in LEXICAL else "ref", value)
            if self.peek()[1] == "/" and self.peek(1)[0] == "word" and value.isupper() and self.peek(1)[1].isupper():
                # `VERTEX/EDGE`: one of the two.
                self.take()
                return Node("alt", items=[Node("lit", value), Node("lit", self.take()[1])])
            return Node("lit" if typed_as_it_is(value) else "ref", value)
        if value == "[":
            inner = self.choice("]", top=False)
            self.take()
            node = Node("opt", items=[inner])
            node.prose = not self.formal and is_prose(inner)
            return node
        if value == "(" and (self.groups() if not self.formal else not self.lists()):
            inner = self.choice(")", top=False)
            self.take()
            return inner
        if self.formal and (value == "(" or (value == ")" and self.typed)):
            self.typed += 1 if value == "(" else -1
            return Node("lit", value)
        if value == "{" and self.formal:
            # `{, x}`: repeated.
            inner = self.choice("}", top=False)
            self.take()
            return Node("rep", items=[inner])
        if self.formal and value in ("]", ")", "}"):
            # (One too many in the page.)
            self.damaged = True
            return None
        if value == "," and self.peek()[0] == "dots":
            # `a, b, ...`: more of the same.
            return None
        return Node("lit", value)

    def lists(self):
        """Whether the parenthesis just read is typed although the formal
        syntax did not quote it: it ends in dots (`PER (a, b, ...)`)."""
        depth, index = 1, self.at
        while index < len(self.found) and depth:
            kind, value, _ = self.found[index]
            depth += (kind == "other" and value == "(") - (kind == "other" and value == ")")
            index += 1
        return depth == 0 and index >= 2 and self.found[index - 2][0] == "dots"

    def groups(self):
        """Whether the parenthesis just read only groups: something follows
        its end that repeats it, or it holds alternatives, or it begins with
        a comma (`(, <name>)*`)."""
        depth, index, bar = 1, self.at, False
        first = self.found[index][1] if index < len(self.found) else None
        while index < len(self.found):
            kind, value, _ = self.found[index]
            if kind == "other" and value == "(":
                depth += 1
            elif kind == "other" and value == ")":
                depth -= 1
                if depth == 0:
                    after = self.found[index + 1] if index + 1 < len(self.found) else END
                    repeated = after[0] == "other" and after[1] in ("*", "+", "?") and after[2]
                    return bar or first in (",", "|") or repeated
            elif kind == "other" and value == "|" and depth == 1:
                bar = True
            index += 1
        return False


def joined(left, right):
    """One choice of what the two are, or are a choice of."""
    options = [option for side in (left, right) for option in (side.items if side.kind == "alt" else [side])]
    return Node("alt", items=options)


def unbalanced(sequence):
    typed = [node.text for item in sequence for node in item.walk() if node.kind == "lit"]
    return typed.count("(") != typed.count(")")


def is_value(node):
    return node.kind == "lit" and node.text[:1] in "\"'"


# Lower-case words that a template spells as they are typed: never the
# name of a placeholder.
TYPED = set("primary_id_as_attribute ls job true false to from in on for by with as of into and or not".split())


def typed_as_it_is(word):
    return word.isupper() or word in TYPED


def is_prose(node):
    """Three words in a row that are not typed in capitals are a sentence,
    not syntax."""
    run = 0
    for item in node.walk():
        if item.kind == "ref" or (item.kind == "lit" and item.text.isalpha() and item.text.islower()):
            run += 1
            if run >= 3:
                return True
        elif item.kind == "lit":
            run = 0
    return False


def read_production(body, name=""):
    """The tree of a production. One that is named like a placeholder
    (`attribute_list`) is written in the notation of the templates."""
    reader = Reader(scan(body), formal="_" not in name, parts=True)
    tree = reader.tree()
    tree.damaged = reader.damaged
    return tree


def read_template(text):
    return Reader(scan(text), formal=False).tree()


# The start of a production, at the start of a line.
DEFINED = r"(?m)^[ \t]*([A-Za-z_][A-Za-z_0-9]*)[ \t]*(?:::?=|=(?![=\"]))"


def is_formal(code):
    return bool(re.search(r"(?m)^[ \t]*[A-Za-z_][A-Za-z_0-9]*[ \t]*::?=", code))


def productions(code):
    """(name, body) of each `name := body` in a block of the formal syntax,
    without its comments. A body ends at an empty line and where its
    options are described (`-S, --SCHEMA  Only the schema`): what follows
    is not syntax."""
    # (Two productions that the page put on one line.)
    code = re.sub(r"[ \t]+([A-Za-z_][A-Za-z_0-9]*[ \t]*::?=)", r"\n\1", without_comments(code))
    parts = re.split(DEFINED, code)
    found = []
    for name, body in zip(parts[1::2], parts[2::2]):
        body = re.split(r"\n[ \t]*\n|\n[ \t]*-{1,2}[A-Za-z][A-Za-z\-]*,", body.lstrip(), maxsplit=1)[0]
        body = " ".join(body.split()).rstrip(";").strip()
        if body:
            found.append((name, body))
    return found


def before_productions(code):
    """What a block of the formal syntax shows above its first production."""
    return re.split(DEFINED, code, maxsplit=1)[0]


def without_comments(code, anywhere=False):
    """`code` without its comments. `anywhere`: a `//` begins one also
    right after a sign (`+= 1;//once`), which the formal syntax quotes."""
    code = re.sub(r"(?m)^[ \t]*(//|#).*\n?", "", code)
    return re.sub(r"(?m)(?<!:)//.*$|[ \t]#.*$" if anywhere else r"(?m)[ \t](//|#).*$", "", code)


# ---------------------------------------------------------------------------
# What stands for a placeholder.

# Names that the formal syntax spells out letter by letter: one sample each.
LEXICAL = {
    "name": "x1", "integer": "1", "real": "1.5", "numeric": "1", "stringLiteral": '"s"',
    "letter": "a", "lowercase": "a", "uppercase": "A", "digit": "1", "CONST_INT": "1",
}  # fmt: skip

# Names that the formal syntax uses for a name it defines in another spelling.
MEANT = {
    "globaAccumName": "globalAccumName",
    "globalAccum": "globalAccumName",
    "vertexAccumName": "localAccumName",
    "edgeAccumName": "localAccumName",
    "loadAccumParam": "loadAccumParams",
    "setVertexTypes": "stepVertexTypes",
    "setEdgeTypes": "stepEdgeTypes",
    "parameterValueJSON": "parmeterValueJSON",
}

# (pattern on the lower-cased name, in a query, in a loading job); the first that matches.
SAMPLES = [
    (r"destination", "TO VERTEX Person VALUES ($0)", None),
    (r"source_object", '"sample"', None),
    (r"vertex_options?$", 'WITH STATS="none"', None),
    (r"object_?type_?name", "Person", None),
    (r"^options$", 'vertex_must_exist="true"', None),
    (r"id_and_attribute_list", "PRIMARY_ID id STRING, a1 INT", None),
    (r"attribute_list|attr_list", "a1 INT, a2 STRING", None),
    (r"parameter_?list", "INT p1", None),
    (r"condition", "x1 > 0", "$1 > 0"),
    (r"type_expr$", "Person", None),
    (r"expr|^(default_|return_)?value$|argument", "1", "$0"),
    (r"privilege", "READ_DATA", None),
    (r"object_?type_plural", "QUERIES", None),
    (r"object_?type", "QUERY", None),
    (r"vertex|v_type|source|target|^type_name", "Person", None),
    (r"edge|e_type", "Knows", None),
    (r"tuple", "My_Tuple", None),
    (r"(^|_)type$|^(field|id|base|primitive)_?type", "INT", None),
    (r"path|descriptor|string|description|password|^pwd$|uri|url|mode$|content|regex|(^|_)glob($|_)|token", '"sample"', None),
    (r"count|num|^[ijkn]$|limit|timeout|size|_ms$|^mp?e$|version|line|percent|^dim", "10", None),
    (r"graph", "g1", None),
    (r"role", "role1", None),
    (r"user|proxy", "user1", None),
    (r"job", "job1", None),
    (r"query", "q1", None),
    (r"queue", "queue1", None),
    (r"session_parameter", "query_timeout", None),
    (r"syntax", "v2", None),
    (r"^parameter$", "SEPARATOR", None),
    (r"file", "f", None),
    (r"attr", "attr1", None),
    (r"secret|alias", "alias1", None),
    (r"tag", "tag1", None),
    (r"table", "t1", None),
    (r"accum", "acc1", None),
    (r"name$|^id$|var$|variable|package|function", "name1", None),
]


def sample(name, loading):
    """The text that stands for a placeholder of this name; None when the
    name tells nothing."""
    if name.isupper():
        # `<VERTEX>`: the word itself.
        return name
    plain = re.sub(r"([a-z])([A-Z])", r"\1_\2", name).lower().strip()
    plain = re.sub(r"[ \-]+", "_", re.sub(r"\d+$", "", plain))
    if re.search(r"statements?$|(^|_)body$", plain):
        # `<LOAD statements>`: nothing, which is allowed there.
        return ""
    if re.search(r"(stmt|call|clause|block)s?$", plain) and not re.search(r"destination", plain):
        # A statement or a part of one: its name does not tell how it reads.
        return None
    for pattern, in_query, in_loading in SAMPLES:
        if re.search(pattern, plain):
            return in_loading if loading and in_loading else in_query
    return None


def unknown(node):
    """Whether a part cannot be written: it has a placeholder of which the
    name tells nothing."""
    return needs(node, lambda name: sample(name, False) is None)


def filled(name, loading):
    text = sample(name, loading)
    return ["name1"] if text is None else [text] if text else []


def plain_fill(loading):
    return lambda name: filled(name, loading)


# What a name of which nothing is known adds to the cost of a statement:
# more than everything else in it.
UNWRITTEN = 1000


class Syntax:
    """The productions by name, and the shortest statement of each."""

    def __init__(self, rules):
        self.rules = rules  # name -> [tree]
        self.short, self.cost = {}, {}
        # Names that are used and not defined; of `unwritten` not even
        # the name tells what to write.
        self.unknown, self.unwritten = set(), set()
        for trees in rules.values():
            for tree in trees:
                for node in tree.walk():
                    if node.kind == "ref" and node.text not in rules and node.text not in LEXICAL:
                        self.unknown.add(node.text)
                        if sample(node.text, False) is None:
                            self.unwritten.add(node.text)
        # Names that can stand for something. Where the syntax allows one
        # of them to be nothing (`[types] [":" alias]`), it is written as
        # something all the same: only so the name is tried where it is used.
        self.solid = set()
        grows = True
        while grows:
            grows = False
            for name, trees in rules.items():
                if name not in self.solid and any(self._something(tree) for tree in trees):
                    self.solid.add(name)
                    grows = True
        # The shortest statement of a name needs those of the names inside
        # it: repeated until none gets shorter.
        for _ in range(len(rules) + 2):
            better = False
            for name, trees in rules.items():
                for tree in trees:
                    best = self.cheapest(tree)
                    if best and (name not in self.cost or best[0] < self.cost[name]):
                        self.cost[name], self.short[name], better = best[0], best[1], True
            if not better:
                break
        # Of statements that cost the same, the one of the first production
        # and of its first alternative: asked again now that all are known.
        for _ in range(len(rules) + 2):
            moved = False
            for name, trees in rules.items():
                found = [best for best in map(self.cheapest, trees) if best and best[0] == self.cost.get(name)]
                if found and found[0][1] != self.short[name]:
                    self.short[name], moved = found[0][1], True
            if not moved:
                break

    def _something(self, tree):
        return any(
            node.kind == "lit"
            or (
                node.kind == "ref"
                and (
                    node.text in LEXICAL
                    or node.text in self.solid
                    or (node.text not in self.rules and bool(filled(node.text, False)))
                )
            )
            for node in tree.walk()
        )

    def cheapest(self, tree):
        """(cost, words) of the best statement of a production, of those
        that differ from the shortest in one place and are not nothing:
        rather not through a production whose brackets do not match,
        rather without a name that is guessed, then the shortest. None
        when there is none, or while a name inside it is not known yet."""
        best = None
        for states in [smallest(tree)] + [changed(smallest(tree), node, state) for node, state, _ in points(tree)]:
            self._damage, self._guesses = int(tree.damaged), 0
            try:
                parts = tokens(tree, states, self._fill_known)
            except KeyError:
                continue
            cost = (self._damage, self._guesses, len(parts))
            if parts and (best is None or cost < best[0]):
                best = (cost, parts)
        return best

    def _fill_known(self, name):
        if name in LEXICAL:
            return [LEXICAL[name]]
        if name in self.rules:
            if name not in self.solid:
                return []
            damage, guesses, _ = self.cost[name]  # KeyError while it is not known yet
            self._damage, self._guesses = self._damage + damage, self._guesses + guesses
            return self.short[name]
        self._guesses += UNWRITTEN if name in self.unwritten else 1
        return filled(name, False)

    def fill(self, loading):
        def fill(name):
            if name in LEXICAL:
                return [LEXICAL[name]]
            if name in self.short:
                return self.short[name]
            if name in self.rules:
                # (Nothing, or only defined by itself.)
                return ["x1"] if name in self.solid else []
            return filled(name, loading)

        return fill

    def unwritable(self, node):
        """Whether a part cannot be written: it needs a name of which
        nothing is known."""
        return needs(
            node,
            lambda name: name in self.unwritten
            or (name in self.solid and self.cost.get(name, (0, UNWRITTEN, 0))[1] >= UNWRITTEN),
        )

    def unjudged(self, tree):
        """Whether every statement of a production needs such a name."""
        best = self.cheapest(tree)
        return best is None or best[0][1] >= UNWRITTEN


# ---------------------------------------------------------------------------
# Finding the syntax in the pages.

# The first word of a statement: a line that begins with one begins a statement.
STARTS = (
    "ABORT ADD ALTER BEGIN CLEAR CREATE DEFINE DELETE DROP END EXPORT GRANT IMPORT INSERT INSTALL INTERPRET LOAD "
    "LS PUT RESUME REVOKE RUN SELECT SET SHOW TYPEDEF UPDATE UPSERT USE"
).split()
MARKS = re.compile(
    r"""(?<![A-Za-z_0-9])<[A-Za-z_][A-Za-z_0-9 \-]*>                  # <placeholder>
      | (?<![A-Za-z_0-9\])\-])\[[^\]\n]*[A-Za-z][^\]\n]*\](?!\s*-)    # [optional], no edge of a pattern
      | [A-Za-z_*>]\|[A-Za-z_<]                                      # one|other
      | [)\]][*?]                                                    # (...)*
      | ,\s*\.\.\.""",
    re.X,
)


def statements(code):
    """The statements of a block that shows one or several templates,
    without their comments. A new one begins after an empty line, after a
    `;`, and at a line that begins with the first word of a statement or
    explains a placeholder (`name = ...`); none of that inside braces."""
    found, current, depth = [], [], 0

    def end():
        if current:
            found.append(" ".join(current))
            current.clear()

    for written in code.strip().splitlines():
        line = without_comments(written, anywhere=True).rstrip()
        if depth == 0:
            first = re.match(r"[A-Za-z_]+", line)
            if not written.strip() or (first and first.group() in STARTS) or re.match(r"[a-z_0-9]+\s*=[^=]", line):
                end()
        if line.strip():
            current.append(line.strip())
            depth = max(0, depth + line.count("{") - line.count("}"))
            if depth == 0 and line.endswith(";"):
                end()
    end()
    return found


# A line that tells what a placeholder stands for: `where params = a [, b]`.
EXPLAINS = re.compile(r"where\s+([a-z_][A-Za-z_0-9]*)\s*=(?!=)\s*(.*[^;\s])$", re.S)


def bare(name):
    """A name without what only its spelling adds: `export_options` and
    `exportOptions` are one."""
    return re.sub(r"[_\- ]", "", name).lower()


def is_template(text, named=()):
    """Whether a statement shows syntax: it has the marks of the notation,
    or a word that its block explains (`named`, bare)."""
    first = re.match(r"\s*([A-Za-z_]+)", text)
    if not first or len(first.group(1)) < 2 or not first.group(1).isupper() or len(text) > 600:
        return False
    # (A call of the REST API, a setting with an address.)
    if re.search(r"://|\s:\d+/|^\s*(GET|POST|PUT|DELETE)\s+[:/]", text):
        return False
    unquoted = re.sub(r'""".*?"""|"[^"\n]*"', '""', text, flags=re.S)
    if any(bare(word) in named for word in re.findall(r"[A-Za-z_][A-Za-z_0-9]*", unquoted) if not word.isupper()):
        return True
    return any(not (mark.group().startswith("<") and type_arguments(mark.group())) for mark in MARKS.finditer(unquoted))


def explain(tree, explained, depth=3):
    """Puts in the place of each placeholder what its block says it stands
    for: `explained` is bare name -> (body, whether in the formal notation)."""
    for node in [node for node in tree.walk() if node.kind == "ref" and bare(node.text) in explained]:
        if not depth or node.parent is None:
            continue
        body, formal = explained[bare(node.text)]
        inner = read_production(body) if formal else read_template(body)
        explain(inner, {name: found for name, found in explained.items() if name != bare(node.text)}, depth - 1)
        node.parent.items[node.slot] = inner
        inner.parent, inner.slot = node.parent, node.slot


def collect(pages_by_site):
    """The templates and the productions of the pages:
    ([(page, text, explained)], [(page, name, body)]), each text once.
    `explained` is what the block of a template says about its
    placeholders, as `explain` takes it."""
    templates, rules = collections.OrderedDict(), collections.OrderedDict()
    for site, pages in pages_by_site.items():
        for url, page in sorted(pages.items()):
            name = f"{site}/{url.split('/' + site + '/', 1)[-1].split('/', 1)[-1]}"
            if url.endswith("/appendix/notations"):
                continue  # documents the notation itself
            for language, code in docs.code_blocks(page):
                if language in ("bash", "console", "json", "scala", "javascript", "yaml", "c++", "java", "python", "xml"):
                    continue
                # What the block says its placeholders stand for: by a
                # production, or by a line that begins with `where`.
                explained = {}
                if is_formal(code):
                    for rule, body in productions(code):
                        rules.setdefault((rule, body), name)
                        explained.setdefault(bare(rule), (body, True))
                    code = before_productions(code)
                if re.search(r"(?m)^\s*(GSQL\s*)?>|^\s*\$ ", code):
                    continue  # a transcript of the shell
                parts = statements(code)
                for part in parts:
                    found = EXPLAINS.match(part)
                    if found:
                        explained.setdefault(bare(found.group(1)), (found.group(2), False))
                for part in parts:
                    if not EXPLAINS.match(part) and is_template(part, explained):
                        used = {bare(word) for word in re.findall(r"[A-Za-z_][A-Za-z_0-9]*", part)}
                        told = {word: found for word, found in explained.items() if word in used}
                        templates.setdefault(" ".join(part.split()), (name, told))
    return (
        [(page, text, told) for text, (page, told) in templates.items()],
        [(page, name, body) for (name, body), page in rules.items()],
    )


# ---------------------------------------------------------------------------
# Writing the statements and judging them.

LOADING = "CREATE LOADING JOB wrapper FOR GRAPH g {\nDEFINE FILENAME f;\n"
WRAPPERS = docs.WRAPPERS + [
    ("after LOAD", LOADING + "LOAD f ", ";\n}\n"),
    ("after a destination of LOAD", LOADING + "LOAD f TO VERTEX Person VALUES ($0) ", ";\n}\n"),
    ("as an expression", "CREATE QUERY wrapper() {\nx1 = ", ";\n}\n"),
    ("as a condition", "CREATE QUERY wrapper() {\nIF ", " THEN\nPRINT 1;\nEND;\n}\n"),
    ("between two values", "CREATE QUERY wrapper() {\nIF 1 ", " 1 THEN\nPRINT 1;\nEND;\n}\n"),
    ("as a type", "CREATE QUERY wrapper() {\n", " x1;\n}\n"),
    ("as the type of an accumulator", "CREATE QUERY wrapper() {\n", " @@a1;\n}\n"),
    ("as parameters", "CREATE QUERY wrapper(", ") {\nPRINT 1;\n}\n"),
    ("in an ACCUM clause", "CREATE QUERY wrapper() {\nR = SELECT x FROM X:x ACCUM ", ";\n}\n"),
    ("in a POST-ACCUM clause", "CREATE QUERY wrapper() {\nR = SELECT x FROM X:x POST-ACCUM ", ";\n}\n"),
    ("as what is printed", "CREATE QUERY wrapper() {\nPRINT ", ";\n}\n"),
    ("after CREATE QUERY", "CREATE QUERY wrapper() ", "\n"),
    ("in a schema", "CREATE VERTEX Wrapper (", ")\n"),
    ("after a vertex type", "CREATE VERTEX Wrapper (PRIMARY_ID id INT) ", "\n"),
    ("in a block", "CREATE QUERY wrapper() {\nIF x1 > 0 THEN\n", "\nEND;\n}\n"),
    ("in a block", "CREATE QUERY wrapper() {\nIF x1 > 0 THEN\n", ";\nEND;\n}\n"),
]
# The forms that take a whole statement.
WHOLE = {
    (prefix, suffix)
    for label, prefix, suffix in WRAPPERS
    if label in ("as written", "in a query", "in a loading job", "in a schema change job", "in a block")
}


OPTION = re.compile(r"-{1,2}[A-Za-z]")
# Stands for a name in the words of a statement, where a context is cut.
HERE = "\0"


class Subject:
    """A template or a production, with the statements written from it."""

    def __init__(self, source, page, label, tree, fills, skip=lambda node: False):
        self.source, self.page, self.label, self.tree, self.fills = source, page, label, tree, fills
        self.key = f"{source}: {label}"
        self.skip = skip
        # Where the statements of a production are tried as well: each the
        # words before and after it in a whole statement that uses it.
        self.contexts = []
        self.asked = {}  # frozen states -> [statement text]
        self.inside = {}  # statement text -> the context it is written in, None for none
        # Set by `judge`: the context in which its statements parse, and
        # the forms in which they do when that is in none.
        self.route, self.frames = None, set()

    def points(self):
        return points(self.tree, self.skip)

    def ask(self, states):
        frozen = tuple(sorted(states.items()))
        if frozen not in self.asked:
            texts = []
            for fill in self.fills:
                own = tokens(self.tree, states, fill)
                # (`-async` alone would parse: as a number that is negated.)
                forms = [] if self.source == "production" and own and OPTION.match(own[0]) else [(own, None)]
                forms += [(before + own + after, index) for index, (before, after) in enumerate(self.contexts)]
                for form, index in forms:
                    text = text_of(form)
                    if text and text not in texts:
                        texts.append(text)
                        self.inside.setdefault(text, index)
            self.asked[frozen] = texts
        return frozen

    def shown(self, frozen):
        """The statement for these states that a report shows: the one in
        the context in which the others parse."""
        texts = self.asked[frozen]
        return next((text for text in texts if self.inside[text] == self.route), texts[0] if texts else "")


def forms_of(parses, texts):
    """{statement: the forms in which it parses}. A `parses` that knows
    one form only gives the set of the statements that parse."""
    found = parses(texts) if texts else {}
    return found if isinstance(found, dict) else {text: {None} for text in found}


def judge(subjects, parses, whole=frozenset({None})):
    """The differences of each subject: (subject, what, statement, part),
    where `part` is what the statement has and the others have not. And of
    each the statement from which the others are changed (None when none
    parses), and whether that one parses as a whole statement.

    `parses` is what `forms_of` takes; `whole` are the forms that take a
    whole statement. A statement of a subject counts as parsing where the
    one it is changed from parses: in one of the same forms, or, for a
    production that is judged inside the statements that use it, there."""
    where = {}

    def parse(texts):
        new = sorted(set(texts) - where.keys())
        found = forms_of(parses, new)
        where.update({text: frozenset(found.get(text, ())) for text in new})

    def frames(subject, frozen):
        # Where a statement parses: (context or None, form). Inside a
        # context only the forms for a whole statement count.
        return {
            (subject.inside[text], form)
            for text in subject.asked[frozen]
            for form in where[text]
            if subject.inside[text] is None or form in whole
        }

    def holds(subject, frozen):
        found = frames(subject, frozen)
        if subject.frames is None:
            return any(route is not None for route, _ in found)
        return bool(found & subject.frames)

    first = {}
    for subject in subjects:
        tree = subject.tree
        starts = [smallest(tree)] + ([chosen(tree)] if chosen(tree) != smallest(tree) else [])
        candidates = starts + [largest(tree)]
        candidates += [changed(start, node, state) for start in starts for node, state, _ in subject.points()]
        first[subject.key] = [subject.ask(states) for states in candidates]
    parse(text for subject in subjects for texts in subject.asked.values() for text in texts)

    # From a statement that parses, each place is changed alone: from one
    # inside a context if there is one, and from one that parses where
    # most of them do (`WITH` alone parses too, as a name).
    bases, lends, second = {}, {}, []
    for subject in subjects:
        candidates = list(dict.fromkeys(first[subject.key]))
        places = [frame for c in candidates for frame in frames(subject, c)]
        places = [frame for frame in places if frame[0] is not None] or places
        most = max(places, key=places.count, default=None)
        base = next((c for c in candidates if most in frames(subject, c)), None)
        bases[subject.key] = base
        found = frames(subject, base) if base is not None else set()
        routes = sorted(route for route, _ in found if route is not None)
        subject.route, subject.frames = (routes[0], None) if routes else (None, found)
        lends[subject.key] = bool(routes) or any(form in whole for _, form in found)
        if base is not None:
            for node, state, _ in subject.points():
                second += subject.asked[subject.ask(changed(dict(base), node, state))]
    parse(second)

    def failing(subject):
        """The places of which no statement that has them parses."""
        found, states = [], [(dict(frozen), frozen) for frozen in subject.asked]
        for node, state, what in subject.points():
            having = [
                frozen
                for values, frozen in states
                if values.get(id(node), default_state(node)) == state and taken(node, values)
            ]
            if having and not any(holds(subject, frozen) for frozen in having):
                found.append((node, state, what))
        return found

    # A part may need another to change with it (a type after a value,
    # not after `_`): each failing place is tried with every other change.
    third = []
    for subject in subjects:
        base, places = bases[subject.key], subject.points()
        fails = failing(subject) if base is not None else []
        if len(fails) * len(places) <= 600:
            for node, state, _ in fails:
                for other, value, _ in places:
                    if other is not node:
                        third += subject.asked[subject.ask(changed(changed(dict(base), other, value), node, state))]
    parse(third)

    found = []
    for subject in subjects:
        base = bases[subject.key]
        if base is None:
            tried = next((subject.shown(frozen) for frozen in first[subject.key] if subject.asked[frozen]), "")
            found.append((subject, "", tried, None))
            continue
        fails, seen, never = failing(subject), set(), []
        for node, state, what in fails:
            more = set(range(node.least + 1, node.least + 3))
            always = node.kind == "rep" and state in more and more <= {s for n, s, _ in fails if n is node}
            if always:
                # (One difference for a repetition that fails however often.)
                state, what = node.least + 1, f"with {show(node)}" + (" more than once" if node.least else "")
            part = node.items[state] if node.kind == "alt" else node if state else None
            # (Of what is inside a part that never parses, nothing is known.)
            if what not in seen and not any(outer is inner for outer in never for inner in ancestors(node)):
                seen.add(what)
                found.append((subject, what, subject.shown(subject.ask(changed(dict(base), node, state))), part))
                if part is not None and (node.kind != "rep" or (always and not node.least)):
                    never.append(part)
    return found, bases, lends


def name_of(subject):
    return subject.label.split(" := ")[0]


def lend(subject, base, contexts, defined, limit=2):
    """Notes for each name that a whole statement uses the words around
    it there: the context in which that name is judged in its turn (`_>`
    is nothing on its own, and an edge in `FROM a -(_>)- b`)."""
    outer = subject.contexts[subject.route] if subject.route is not None else ([], [])
    seen = {name_of(subject)}
    for node in subject.tree.walk():
        if node.kind != "ref" or node.text not in defined or node.text in seen or len(contexts[node.text]) >= limit:
            continue
        seen.add(node.text)
        parts = tokens(subject.tree, changed(dict(base), node, 0), subject.fills[0], node, [HERE])
        if parts.count(HERE) == 1:
            at = parts.index(HERE)
            contexts[node.text].append((outer[0] + parts[:at], parts[at + 1 :] + outer[1]))


def first_causes(lost, groups):
    """Of the names of which nothing parses, those that do not owe it to
    another of them."""
    uses = {
        name: {node.text for subject in groups[name] for node in subject.tree.walk() if node.kind == "ref"}
        & lost - {name}
        for name in lost
    }

    def reach(name):
        seen, todo = set(), [name]
        while todo:
            for other in uses[todo.pop()]:
                if other not in seen:
                    seen.add(other)
                    todo.append(other)
        return seen

    reached = {name: reach(name) for name in lost}
    # (Two that use each other are both a first cause.)
    return {name for name in lost if all(name in reached[other] for other in reached[name])}


def differences(templates, rules, parses, whole=frozenset({None})):
    """Every difference between the syntax of the pages and the grammar:
    ([{key, page, what, statement}], what was looked at). `parses` and
    `whole` are those of `judge`."""
    # A block that parses as it is written is an example, not a template.
    examples = forms_of(parses, sorted(text for _, text, told in templates if not told))
    templates = [entry for entry in templates if not examples.get(entry[1])]
    by_name = collections.OrderedDict()
    for page, name, body in rules:
        if name not in LEXICAL:
            by_name.setdefault(name, []).append((page, body, read_production(body, name)))
    # (`DMLSubStmt` where `dmlSubStmt` is defined: the same name.)
    spelled = {name.lower(): name for name in reversed(by_name)}
    for bodies in by_name.values():
        for _, _, tree in bodies:
            for node in tree.walk():
                if node.kind == "ref" and node.text not in by_name and node.text not in LEXICAL:
                    node.text = MEANT.get(node.text, spelled.get(node.text.lower(), node.text))
    syntax = Syntax({name: [tree for _, _, tree in bodies] for name, bodies in by_name.items()})
    of_templates = []
    for page, text, told in templates:
        tree = read_template(text)
        explain(tree, told)
        of_templates.append(Subject("template", page, text, tree, [plain_fill(False), plain_fill(True)], unknown))
    of_rules = [
        Subject("production", page, f"{name} := {body}", tree, [syntax.fill(False), syntax.fill(True)], syntax.unwritable)
        for name, bodies in by_name.items()
        for page, body, tree in bodies
    ]
    subjects = of_templates + of_rules
    found, bases, lends = judge(subjects, parses, whole)
    # A production that others use is judged inside the whole statements
    # that use it, the nearest first: those lend their words to the names
    # they use, which lend them on once they parse there.
    defined = {name_of(subject) for subject in of_rules}
    used = {
        node.text
        for subject in of_rules
        for node in subject.tree.walk()
        if node.kind == "ref" and node.text != name_of(subject)
    }
    contexts, settled, inside = collections.defaultdict(list), set(), 0
    # (`FROM x` alone parses too, as a variable `x` of the type `FROM`:
    # only what no production uses is a statement for sure.)
    lenders = [subject for subject in of_rules if lends[subject.key] and name_of(subject) not in used]
    for _ in range(12):
        for subject in lenders:
            if not subject.tree.damaged:
                lend(subject, bases[subject.key], contexts, defined)
        borrowers = [subject for subject in of_rules if subject.key not in settled and contexts[name_of(subject)]]
        if not borrowers:
            break
        for subject in borrowers:
            subject.contexts, subject.asked, subject.inside = list(contexts[name_of(subject)]), {}, {}
        again, more, lending = judge(borrowers, parses, whole)
        found = [entry for entry in found if not any(entry[0] is subject for subject in borrowers)] + again
        bases.update(more)
        lends.update(lending)
        settled |= {subject.key for subject in borrowers}
        lenders = [subject for subject in borrowers if subject.frames is None]
        inside += len(lenders)
    order = {subject.key: index for index, subject in enumerate(subjects)}
    found.sort(key=lambda entry: order[entry[0].key])

    # A production of which nothing parses takes with it those that use
    # it: only the first cause is a difference. And of one that needs a
    # name of which nothing is known, nothing can be said.
    groups = collections.defaultdict(list)
    for subject in of_rules:
        groups[name_of(subject)].append(subject)
    lost = {name for name, group in groups.items() if all(bases[subject.key] is None for subject in group)}
    causes = first_causes(lost, groups)
    out, unjudged, following = [], [], []
    for subject, what, statement, part in found:
        if subject.source == "production" and not what:
            # (Or only options, which no production uses.)
            if syntax.unjudged(subject.tree) or not any(subject.asked.values()):
                unjudged.append(subject.label)
                continue
            if name_of(subject) in lost - causes or mentions(subject.tree, lost - {name_of(subject)}):
                following.append(subject.label)
                continue
        elif subject.source == "production" and part is not None and mentions(part, lost):
            following.append(f"{subject.label} | {what}")
            continue
        elif not what and unknown(subject.tree):
            unjudged.append(subject.label)
            continue
        out.append({"key": subject.key, "page": subject.page, "what": what, "statement": statement})
    looked = {
        "templates": len(of_templates),
        "examples": sum(1 for forms in examples.values() if forms),
        "productions": len(of_rules),
        "names": len(by_name),
        "parsing": sum(1 for subject in subjects if bases[subject.key] is not None),
        "undefined": sorted(syntax.unknown),
        "inside": inside,
        "unjudged": unjudged,
        "following": following,
    }
    return out, looked


class Parser:
    """`parses` for `judge`: writes every statement in every form and asks
    the tree-sitter CLI in which of them it parses. Its `whole` are the
    forms that take a whole statement."""

    def __init__(self, work):
        self.work, self.files = work, 0
        self.forms = sorted({(prefix, suffix) for _, prefix, suffix in WRAPPERS})
        self.whole = {index for index, form in enumerate(self.forms) if form in WHOLE}

    def __call__(self, texts):
        paths = {}
        for text in texts:
            for index, (prefix, suffix) in enumerate(self.forms):
                self.files += 1
                path = self.work / f"{self.files:07d}.gsql"
                path.write_text(prefix + text + suffix)
                paths[path] = (text, index)
        failing = docs.parse_errors(paths) if paths else {}
        found = {text: set() for text in texts}
        for path, (text, index) in paths.items():
            if str(path) not in failing:
                found[text].add(index)
        return found


def pages_of(site, version, refresh):
    docs.SITE_NAME = site
    docs.SITE_PREFIX = docs.SITE.format(site=site, version=version)
    cache = ROOT / "target" / "docs-examples" / (version if site == "gsql-ref" else f"{site}-{version}")
    cache.mkdir(parents=True, exist_ok=True)
    return docs.crawl(version, cache, refresh)


def main():
    parser_ = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser_.add_argument("--version", default="4.3", help="version of the documentation (default 4.3)")
    parser_.add_argument("--report", help="where to write every difference found, as JSON")
    parser_.add_argument("--refresh", action="store_true", help="download the pages again")
    parser_.add_argument("--test", action="store_true", help="run the built-in assertions and exit")
    args = parser_.parse_args()
    if args.test:
        self_test()
        print("ok")
        return

    pages = {site: pages_of(site, args.version, args.refresh) for site in ("gsql-ref", "tigergraph-server")}
    templates, rules = collect(pages)
    with tempfile.TemporaryDirectory(prefix="gsql-docs-templates-") as work:
        parses = Parser(Path(work))
        found, looked = differences(templates, rules, parses, parses.whole)

    known = json.loads(KNOWN.read_text()) if KNOWN.exists() else {"version": args.version, "known": []}
    groups = {(d["key"], d["what"]): group for group in known["known"] for d in group["differences"]}
    for difference in found:
        group = groups.get((difference["key"], difference["what"]), {})
        difference["kind"], difference["reason"] = group.get("kind"), group.get("reason")
    new = [d for d in found if not d["kind"]]
    gone = sorted(set(groups) - {(d["key"], d["what"]) for d in found})

    total = looked["templates"] + looked["productions"]
    print(
        f"{sum(map(len, pages.values()))} pages: {looked['templates']} templates and"
        f" {looked['productions']} productions of {looked['names']} names"
        f" ({looked['examples']} more blocks parse as they are written: examples)"
    )
    print(
        f"a statement parses from {looked['parsing']} of {total};"
        f" {looked['inside']} productions are judged inside a statement that uses them"
    )
    print(
        f"not judged: {len(looked['unjudged'])} that need a name of which nothing is known or are options"
        f" that no production uses, {len(looked['following'])} that follow from another difference"
    )
    counts = [f"{sum(1 for d in found if d['kind'] == kind)} where {told}" for kind, told in KINDS.items()]
    print(f"{len(found)} differences: {', '.join(counts)}; {len(new)} new")
    for group in known["known"]:
        count = sum(1 for d in found if d["reason"] == group["reason"])
        if group["kind"] == "gap" and count:
            print(f"    gap ({count}): {group['reason']}")
    for difference in new:
        print(f"\n{difference['key']}\n    page: {difference['page']}")
        what = difference["what"]
        print(f"    {'does not parse ' + what if what else 'no statement written from it parses'}")
        print(f"    tried: {difference['statement'][:300]}")
    if gone:
        print(f"\n{len(gone)} known differences are gone (remove them from {KNOWN.relative_to(ROOT)}):")
        for key, what in gone:
            print(f"    {key[:120]}{' | ' + what if what else ''}")
    if (new or gone) and known["version"] != args.version:
        print(f"\n(The known differences are those of version {known['version']} of the documentation.)")
    if args.report:
        Path(args.report).write_text(json.dumps({"differences": found, **looked}, indent=1, ensure_ascii=False) + "\n")
    sys.exit(1 if new or gone else 0)


# ---------------------------------------------------------------------------
# Built-in assertions (`--test`).


def all_statements(tree, fill):
    """Every statement that changing one place of the shortest gives."""
    states = [smallest(tree)] + [changed(smallest(tree), node, state) for node, state, _ in points(tree)]
    return sorted({text_of(tokens(tree, s, fill)) for s in states})


def self_test():
    fill = plain_fill(False)

    # Optional parts, nested: an inner one brings the outer one with it.
    tree = read_template("RUN JOB [-n [ first_line_num , ] last_line_num ] job_name")
    assert all_statements(tree, fill) == ["RUN JOB -n 10 job1", "RUN JOB -n 10, 10 job1", "RUN JOB job1"], all_statements(tree, fill)

    # A `|` between two words is a choice of the two; typed parentheses stay.
    tree = read_template("TO VERTEX|EDGE object_name VALUES ( id_expr [, attr_expr ]*)")
    assert all_statements(tree, fill) == [
        "TO EDGE name1 VALUES (1)",
        "TO VERTEX name1 VALUES (1)",
        "TO VERTEX name1 VALUES (1, 1)",
        "TO VERTEX name1 VALUES (1, 1, 1)",
    ], all_statements(tree, fill)
    assert text_of(tokens(tree, smallest(tree), plain_fill(True))) == "TO VERTEX name1 VALUES ($0)"
    assert text_of(["x", "=", "1", ";", ";", "@@", "y", ".", "f", "(", "1", ",", "2", ")", ";"]) == "x = 1; @@y.f (1, 2);"

    # Placeholders in angle brackets, a parenthesis that only groups, `?`.
    tree = read_template("CREATE ROLE <role_name> (, <role_name>)* [ON GRAPH <graph_name>]")
    assert all_statements(tree, fill) == [
        "CREATE ROLE role1",
        "CREATE ROLE role1 ON GRAPH g1",
        "CREATE ROLE role1, role1",
        "CREATE ROLE role1, role1, role1",
    ], all_statements(tree, fill)
    tree = read_template("SHOW DEFAULT ROLES (IN GRAPH <graph_name>)?")
    assert all_statements(tree, fill) == ["SHOW DEFAULT ROLES", "SHOW DEFAULT ROLES IN GRAPH g1"], all_statements(tree, fill)

    # Inside brackets a `|` parts all that is in them; between two values it
    # is a choice of the values. Brackets that hold only alternatives are a
    # choice: leaving it out is no place of difference.
    tree = read_template("GRANT READ ON [VERTEX|EDGE] <type_name> IN [GRAPH <graph_name>|GLOBAL] TO <role_name>")
    assert show(tree) == "GRANT READ ON [(VERTEX | EDGE)] <type_name> IN [(GRAPH <graph_name> | GLOBAL)] TO <role_name>", show(tree)
    assert "GRANT READ ON EDGE Person IN TO role1" in all_statements(tree, fill), all_statements(tree, fill)
    assert "GRANT READ ON Person IN GLOBAL TO role1" in all_statements(tree, fill)
    assert not any(what.startswith("without") for _, _, what in points(tree))
    tree = read_template('ADD VERTEX Vertex_Type_Name [WITH [STATS="none"|"outdegree_by_edgetype"][primary_id_as_attribute="true"]]')
    assert 'ADD VERTEX Person WITH STATS = "outdegree_by_edgetype"' in all_statements(tree, fill), all_statements(tree, fill)
    assert 'ADD VERTEX Person WITH primary_id_as_attribute = "true"' in all_statements(tree, fill)

    # Quoted signs are typed without the quotes; a string keeps them; a
    # lower-case preposition is typed, not filled; so is a `*`.
    tree = read_template('TAGS "(" tag_name (, tag_name)* ")" BY [ OR | OVERWRITE ]')
    assert all_statements(tree, fill) == [
        "TAGS (tag1) BY",
        "TAGS (tag1) BY OR",
        "TAGS (tag1) BY OVERWRITE",
        "TAGS (tag1, tag1) BY",
        "TAGS (tag1, tag1, tag1) BY",
    ], all_statements(tree, fill)
    tree = read_template('EXPORT GRAPH (ALL|GraphNameList) to "/path/to/export"')
    assert all_statements(tree, fill) == ['EXPORT GRAPH ALL to "/path/to/export"', 'EXPORT GRAPH g1 to "/path/to/export"'], all_statements(tree, fill)
    tree = read_template("SELECT *|attribute_name FROM vertex_type_name [LIMIT k]")
    assert all_statements(tree, fill) == ["SELECT * FROM Person", "SELECT * FROM Person LIMIT 10", "SELECT attr1 FROM Person"], all_statements(tree, fill)
    tree = read_template('CREATE DATA_SOURCE s1 = """{ "type": "<type>" }""" FOR GRAPH <graph_name>')
    assert all_statements(tree, fill) == ['CREATE DATA_SOURCE name1 = """{ "type": "<type>" }""" FOR GRAPH g1'], all_statements(tree, fill)

    # `VERTEX/EDGE`, `...`; type arguments are no placeholders, a word in
    # capitals between angle brackets is that word.
    tree = read_template("GRANT <privilege_name1> ON VERTEX/EDGE <type_name> TO <user_name> (, <user_name2>)*")
    assert "GRANT READ_DATA ON EDGE Person TO user1" in all_statements(tree, fill), all_statements(tree, fill)
    tree = read_template("CREATE GRAPH Graph_Name (Vertex_Or_Edge_Type, Vertex_Or_Edge_Type...) [WITH ADMIN username]")
    assert all_statements(tree, fill) == ["CREATE GRAPH g1 (Person, Person)", "CREATE GRAPH g1 (Person, Person) WITH ADMIN user1"]
    tree = read_template("TYPEDEF TUPLE <INT a, STRING b> Tuple_Name")
    assert all_statements(tree, fill) == ["TYPEDEF TUPLE < INT name1, STRING name1 > My_Tuple"], all_statements(tree, fill)
    tree = read_template("SHOW <VERTEX> | <EDGE> [ <name> | -r <regex> ]")
    assert all_statements(tree, fill) == ["SHOW EDGE", "SHOW VERTEX", 'SHOW VERTEX -r "sample"', "SHOW VERTEX name1"], all_statements(tree, fill)

    # Words for the reader are left out, and are no place of difference.
    tree = read_template("CREATE LOADING JOB job_name FOR GRAPH Graph_Name { [zero or more DEFINE statements;] }")
    assert all_statements(tree, fill) == ["CREATE LOADING JOB job1 FOR GRAPH g1 { }"], all_statements(tree, fill)
    tree = read_template("CREATE LOADING JOB <job_name> FOR GRAPH <graph_name> { <DEFINE statements> <LOAD statements> }")
    assert all_statements(tree, fill) == ["CREATE LOADING JOB job1 FOR GRAPH g1 { }"], all_statements(tree, fill)

    # A block of several templates, one over several lines, a body in
    # braces, comments, and what explains a placeholder.
    assert statements("SHOW LOADING STATUS job_id|ALL\nABORT LOADING JOB job_id|ALL\nRESUME LOADING JOB job_id") == [
        "SHOW LOADING STATUS job_id|ALL",
        "ABORT LOADING JOB job_id|ALL",
        "RESUME LOADING JOB job_id",
    ]
    assert statements("GRANT ROLE <role_name1> [ON GRAPH <graph_name>]\nTO <username1>") == [
        "GRANT ROLE <role_name1> [ON GRAPH <graph_name>] TO <username1>"
    ]
    assert statements('DEFINE FILENAME filevar ["=" filepath_string ];\nfilepath_string = (path | "all:" path)\nwhere path = name') == [
        'DEFINE FILENAME filevar ["=" filepath_string ];',
        'filepath_string = (path | "all:" path) where path = name',
    ]
    assert statements("CREATE QUERY <name>() {\n  // the body\n\nSET x = 1;//one\n  RETURN <value>; # last\n}\nRUN QUERY <name>()") == [
        "CREATE QUERY <name>() { SET x = 1; RETURN <value>; }",
        "RUN QUERY <name>()",
    ]
    tree = read_template('ADD PAIR "(" FROM a, TO b (| FROM a, TO b)* ")"')
    assert show(tree) == "ADD PAIR ( FROM <a> , TO <b> (| FROM <a> , TO <b>)* )", show(tree)
    # A placeholder of which the name tells nothing is no place of difference.
    tree = read_template("LOAD file_var destination_clause [TAGS clause] [USING parameter=value]")
    assert [what for _, _, what in points(tree, unknown)] == ["with [USING <parameter> = <value>]", "without [USING <parameter> = <value>]"]
    assert all_statements(tree, plain_fill(True))[0] == "LOAD f TO VERTEX Person VALUES ($0)"
    assert is_template("SHOW LOADING STATUS job_id|ALL") and is_template("ALTER PASSWORD [<user1>]")
    assert not is_template("CREATE VERTEX Person (PRIMARY_ID id STRING, tags SET<INT>)")
    assert not is_template("PRINT result[result.id];")
    assert not is_template('filepath_string = (path | "all:" path)')
    assert not is_template("DELETE :14240/gsql/v1/secrets/<alias>")
    assert not is_template("FROM (s:Student) -[e:visited]-> (c:Country)")
    assert not is_template("TYPEDEF TUPLE <FLOAT weight> Edge_Weight;")

    # What a block says a placeholder stands for is put in its place.
    told = EXPLAINS.match("where vertex_params = DIMENSION=dim [, INDEX=i_type]")
    assert told and told.groups() == ("vertex_params", "DIMENSION=dim [, INDEX=i_type]")
    assert not EXPLAINS.match("iter = iter + 1;") and not EXPLAINS.match("where x == y")
    assert is_template("ALTER VERTEX v ADD VECTOR ATTRIBUTE a(vertex_params);", {"vertexparams"})
    assert not is_template("ALTER VERTEX v ADD VECTOR ATTRIBUTE a(vertex_params);")
    tree = read_template("ADD VECTOR ATTRIBUTE vec_name(vertex_params);")
    explain(tree, {"vertexparams": ("DIMENSION=dim [, INDEX=i_type]", False)})
    assert all_statements(tree, fill) == [
        "ADD VECTOR ATTRIBUTE name1 (DIMENSION = 10);",
        "ADD VECTOR ATTRIBUTE name1 (DIMENSION = 10, INDEX = INT);",
    ], all_statements(tree, fill)
    tree = read_template('EXPORT GRAPH ALL [<export_options>] TO "<directory_name>"')
    explain(tree, {"exportoptions": ("(-S | --SCHEMA | -P | --PASSWORD pwd)", True)})
    assert all_statements(tree, fill) == [
        'EXPORT GRAPH ALL --PASSWORD "sample" TO "<directory_name>"',
        'EXPORT GRAPH ALL --SCHEMA TO "<directory_name>"',
        'EXPORT GRAPH ALL -P TO "<directory_name>"',
        'EXPORT GRAPH ALL -S TO "<directory_name>"',
        'EXPORT GRAPH ALL TO "<directory_name>"',
    ], all_statements(tree, fill)

    # The formal syntax: quoted signs, groups, repetition, names of
    # productions, comments, a choice that the page did not group.
    code = 'RUN [<x>]\n\na := B "(" c ")"  // first\n      # between\n      [d];\n\nc ::=\n\nC | "x"  # either\n\n  -C  the first\n## Next ##\nd = e  f := g\n -G, --GO  goes\n'
    assert productions(code) == [("a", 'B "(" c ")" [d]'), ("c", 'C | "x"'), ("d", "e"), ("f", "g")], productions(code)
    assert is_formal(code) and not is_formal("x = (a | b)")
    assert statements(before_productions(code)) == ["RUN [<x>]"]
    assert read_production('"(" a ["," [b]* ")"').damaged and not read_production('"(" a ["," b]* ")"').damaged
    assert show(read_production('RETURNS "(" baseType | accumType ")"')) == "RETURNS ( (<baseType> | <accumType>) )"
    assert show(read_production('expr "[" vSetProj {, vSetProj} "]"')) == "<expr> [ <vSetProj> (, <vSetProj>)* ]"
    assert show(read_production('"(" expr ["," expr]*] ")"')) == "( <expr> (, <expr>)* )"
    assert show(read_production('CREATE DIRECTED|UNDIRECTED EDGE name ("|" name)*')) == "CREATE (DIRECTED | UNDIRECTED) EDGE <name> (| <name>)*"
    assert show(read_production("PER (alias_1, alias_2, ...) | CONST_INT")) == "(PER ( <alias_1> , <alias_2> ) | <CONST_INT>)"
    # A production that is named like a placeholder is written as a template.
    tree = read_production('WITH [STATS="none"|"all"] | id_name PRIMARY KEY "(" key_list ")"', "vertex_option")
    assert show(tree) == '(WITH [STATS = ("none" | "all")] | <id_name> PRIMARY KEY ( <key_list> ))', show(tree)
    rules = {
        "installQuery": [read_production('INSTALL QUERY [installOptions] ( "*" | ALL | queryName ["," queryName]* )')],
        "queryName": [read_production("name")],
        "globalAccumName": [read_production('"@@"accumName')],
        "accumName": [read_production("name")],
        "stmts": [read_production('(stmt ";")+')],
        "stmt": [read_production('oddStmt | CONTINUE | globalAccumName "+=" expr')],
        "pattern": [read_production('[sourceSet] ["-" "(" edge ")" "-" pattern]')],
        "sourceSet": [read_production('[name] [":" name]')],
        "patterns": [read_production('pattern ["," pattern]'), read_production('pattern [";" pattern')],
    }
    syntax = Syntax(rules)
    assert text_of(syntax.short["installQuery"]) == "INSTALL QUERY *", syntax.short["installQuery"]
    assert text_of(syntax.short["globalAccumName"]) == "@@x1"
    # Not through a name that is not defined; not nothing at all.
    assert text_of(syntax.short["stmts"]) == "CONTINUE;", syntax.short["stmts"]
    assert text_of(syntax.short["pattern"]) == "x1", syntax.short["pattern"]
    assert text_of(syntax.short["patterns"]) == "x1", syntax.short["patterns"]
    assert syntax.cost["patterns"] == (0, 0, 1) and syntax.cost["stmt"] == (0, 0, 1), (syntax.cost["patterns"], syntax.cost["stmt"])
    twice = Syntax({"from": [read_production("first | second")], "first": [read_production("FROM name")], "second": [read_production("FROM a | name)")]})
    assert text_of(twice.short["second"]) == "x1" and text_of(twice.short["from"]) == "FROM x1", twice.short
    # Of two that are as short, the first, also when it is known later.
    first = Syntax({"edge": [read_production("plain | star")], "star": [read_production('[plain] "*"')], "plain": [read_production('"_" | ANY')]})
    assert text_of(first.short["edge"]) == "_" and text_of(first.short["star"]) == "*", first.short
    assert all_statements(rules["installQuery"][0], syntax.fill(False)) == [
        "INSTALL QUERY *",
        "INSTALL QUERY ALL",
        "INSTALL QUERY name1 *",
        "INSTALL QUERY x1",
        "INSTALL QUERY x1, x1",
        "INSTALL QUERY x1, x1, x1",
    ], all_statements(rules["installQuery"][0], syntax.fill(False))
    assert syntax.unknown == {"installOptions", "expr", "oddStmt", "edge"}, syntax.unknown
    assert syntax.unwritten == {"installOptions", "oddStmt"}, syntax.unwritten
    assert needs(read_production("a [odd] (b | odd)"), {"odd"}.__contains__) is False
    assert needs(read_production("a (odd | b odd)+"), {"odd"}.__contains__) is True
    assert [what for _, _, what in points(rules["stmt"][0], syntax.unwritable)] == [
        "with CONTINUE of (<oddStmt> | CONTINUE | <globalAccumName> += <expr>)",
        "with <globalAccumName> += <expr> of (<oddStmt> | CONTINUE | <globalAccumName> += <expr>)",
    ]
    assert not syntax.unjudged(rules["stmt"][0]) and syntax.unjudged(read_production("ODD oddStmt [name]"))

    # Judging: a part is a difference when no statement that has it parses,
    # and a template when nothing written from it parses.
    def parses(texts):
        return {text for text in texts if "ESCAPE" not in text and not text.startswith("FLY") and not text.endswith("WITH")}

    labels = ["x LIKE y [ESCAPE z] [LIMIT k]", "FLY [HIGH]", "ESCAPE [NOW|LATER]", "ADD x [WITH [A][B]]", "ON [VERTEX|EDGE] x"]
    subjects = [Subject("template", "p", label, read_template(label), [fill]) for label in labels]
    found, bases, _ = judge(subjects, parses)
    assert [(subject.label, what) for subject, what, _, _ in found] == [
        ("x LIKE y [ESCAPE z] [LIMIT k]", "with [ESCAPE <z>]"),
        ("FLY [HIGH]", ""),
        ("ESCAPE [NOW|LATER]", ""),
    ], [(subject.label, what) for subject, what, _, _ in found]
    assert bases[subjects[3].key] is not None

    # Two places that both have to change: the choice in brackets is made.
    def parses_policy(texts):
        return {text for text in texts if re.fullmatch(r"IN (GLOBAL|GRAPH g1) ON \(attr1\)", text)}

    subject = Subject("template", "p", "policy", read_template("IN [GLOBAL | GRAPH graph_name] ON ( [attr_name] ) [-n]"), [fill])
    found, bases, _ = judge([subject], parses_policy)
    assert [what for _, what, _, _ in found] == ["without [<attr_name>]", "with [-n]"], [what for _, what, _, _ in found]

    # The statement to start from parses where most of them do: `WITH`
    # alone is a name, the others are options of a vertex type.
    def parses_options(texts):
        return {text: {"name"} if text == "WITH" else {"option"} for text in texts if "C" not in text}

    subject = Subject("template", "p", "options", read_template("WITH [A] [B] [C]"), [fill])
    found, bases, _ = judge([subject], parses_options)
    assert [what for _, what, _, _ in found] == ["with [C]"], [what for _, what, _, _ in found]

    # A repetition that fails however often it repeats is one difference.
    def parses_once(texts):
        return {
            text
            for text in texts
            if text in ("DROP name1", "DROP name1, name1", "ADD name1", "KEEP name1; name1", "SET name1")
            or re.fullmatch(r"LET name1( TO A(, name1)*)?", text)
        }

    # Of what is inside a part that never parses, nothing is said.
    labels = ("DROP x [, x]*", "ADD x [, x]*", "KEEP x [; x]+", "SET x [TO (A|B) [, y]*]", "LET x [TO (A|B) [, y]*]")
    subjects = [Subject("template", "p", label, read_template(label), [fill]) for label in labels]
    found, bases, _ = judge(subjects, parses_once)
    assert [(subject.label, what) for subject, what, _, _ in found] == [
        ("DROP x [, x]*", "with (, <x>)* twice"),
        ("ADD x [, x]*", "with (, <x>)*"),
        ("KEEP x [; x]+", "with (; <x>)+ more than once"),
        ("SET x [TO (A|B) [, y]*]", "with [TO (A | B) (, <y>)*]"),
        ("LET x [TO (A|B) [, y]*]", "with B of (A | B)"),
    ], [(subject.label, what, text) for subject, what, text, _ in found]

    # An example among the templates; a production that parses only inside
    # the one that uses it; what follows from a first cause; a production
    # that needs a name of which nothing is known.
    def parses_whole(texts):
        return {text for text in texts if re.fullmatch(r"SELECT x1( WHERE 1)?( LIMIT 1)?|PRINT \[x\]", text)}

    found, looked = differences(
        [("p", "PRINT [x]", {}), ("p", "SHOW [ALL]", {})],
        [
            ("p", "block", "SELECT name [WhereClause] [limitClause] [odd] [TRY lost]"),
            ("p", "whereClause", "WHERE expr [AND expr]"),
            ("p", "limitClause", "LIMIT expr"),
            ("p", "lost", "FLY expr"),
            ("p", "follows", "TRY lost"),
            ("p", "strange", "ODD odd"),
        ],
        parses_whole,
    )
    assert [(d["key"], d["what"]) for d in found] == [
        ("template: SHOW [ALL]", ""),
        ("production: whereClause := WHERE expr [AND expr]", "with [AND <expr>]"),
        ("production: lost := FLY expr", ""),
    ], [(d["key"], d["what"]) for d in found]
    assert (looked["templates"], looked["examples"], looked["productions"], looked["parsing"]) == (1, 1, 6, 3), looked
    assert looked["unjudged"] == ["strange := ODD odd"], looked["unjudged"]
    assert looked["following"] == [
        "block := SELECT name [WhereClause] [limitClause] [odd] [TRY lost] | with [TRY <lost>]",
        "follows := TRY lost",
    ], looked["following"]

    # A part that is nothing on its own is tried inside the whole
    # statements that use it, through the productions in between. Options
    # are only tried there.
    def parses_edges(texts):
        passing = [
            text
            for text in texts
            if re.fullmatch(r"_|-fast|RUN( -fast| -slow x1)? x1|FROM _ - \((_|_ >|< _|\(_\))\) - _", text)
        ]
        return {text: {"statement" if text.startswith(("FROM", "RUN")) else "part"} for text in passing}

    found, looked = differences(
        [],
        [
            ("p", "block", 'FROM vertex "-" "(" edge ")" "-" vertex'),
            ("p", "vertex", '"_"'),
            ("p", "edge", 'atom | "(" edge ")" | edge "." edge'),
            ("p", "atom", 'kind | kind ">" | "<" kind | kind "<"'),
            ("p", "kind", '"_"'),
            ("p", "run", "RUN [options] name"),
            ("p", "options", '"-fast" | "-slow" name | "-odd"'),
            ("p", "others", '"-one" | "-two"'),
        ],
        parses_edges,
        {"statement"},
    )
    assert [(d["key"], d["what"], d["statement"]) for d in found] == [
        ("production: edge := atom | \"(\" edge \")\" | edge \".\" edge", "with <edge> . <edge> of (<atom> | ( <edge> ) | <edge> . <edge>)", "FROM _ - (_._) - _"),
        ("production: atom := kind | kind \">\" | \"<\" kind | kind \"<\"", "with <kind> < of (<kind> | <kind> > | < <kind> | <kind> <)", "FROM _ - (_ <) - _"),
        ("production: options := \"-fast\" | \"-slow\" name | \"-odd\"", "with -odd of (-fast | -slow <name> | -odd)", "RUN -odd x1"),
    ], [(d["key"], d["what"], d["statement"]) for d in found]
    assert looked["unjudged"] == ['others := "-one" | "-two"'] and looked["inside"] == 5, looked
    assert first_causes({"a", "b", "c"}, {"a": [subjects[0]], "b": [subjects[1]], "c": [subjects[2]]}) == {"a", "b", "c"}


if __name__ == "__main__":
    main()
