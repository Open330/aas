#!/usr/bin/env python3
"""Checks what the aas Usage widget shows for a given `aas usage --json` response.

BarShelf evaluates the `${...}` expressions in workflow.json. This evaluates the same file with the
few functions it uses, so a wrong colour or number is caught without BarShelf.
"""

import json
import re
import unittest
from pathlib import Path

WORKFLOW = Path(__file__).parent / "barshelf-aas-usage" / "workflow.json"
NOW = 2_000_000_000_000
HOUR = 3_600_000
TOKEN = re.compile(r"\s*('[^']*'|[(),]|[^\s(),']+)")


def parse(tokens):
    head = tokens.pop(0)
    if head.startswith("'"):
        return ("literal", head[1:-1])
    if tokens and tokens[0] == "(":
        tokens.pop(0)
        args = []
        while tokens[0] != ")":
            args.append(parse(tokens))
            if tokens[0] == ",":
                tokens.pop(0)
        tokens.pop(0)
        return ("call", head, args)
    if head == "null":
        return ("literal", None)
    if re.fullmatch(r"-?\d+(\.\d+)?", head):
        return ("literal", float(head))
    return ("path", head.removeprefix("$.").split("."))


def text(value):
    if value is None:
        return ""
    if isinstance(value, bool):
        return str(value).lower()
    if isinstance(value, float) and value.is_integer():
        return str(int(value))
    return str(value)


def compare(a, b):
    """Numeric when both sides are numbers, else by text, as BarShelf does."""
    if any(isinstance(side, (str, type(None))) for side in (a, b)):
        a, b = text(a), text(b)
    return (a > b) - (a < b)


FUNCTIONS = {
    "string": text,
    "concat": lambda *args: "".join(map(text, args)),
    "count": lambda items: float(len(items or [])),
    "now": lambda: float(NOW),
    "coalesce": lambda *args: next((a for a in args if a not in (None, "")), None),
    "if": lambda cond, yes, no=None: yes if cond else no,
    "and": lambda *args: all(args),
    "or": lambda *args: any(args),
    "not": lambda value: not value,
    "eq": lambda a, b: a == b,
    "ne": lambda a, b: a != b,
    "gt": lambda a, b: compare(a, b) > 0,
    "gte": lambda a, b: compare(a, b) >= 0,
    "lt": lambda a, b: compare(a, b) < 0,
    "lte": lambda a, b: compare(a, b) <= 0,
    "sub": lambda a, b: (a or 0) - (b or 0),
    "div": lambda a, b: (a or 0) / b if b else 0.0,
    "min": lambda *args: min(a for a in args if a is not None),
    "max": lambda *args: max(a for a in args if a is not None),
    "round": lambda value, digits=0: None
    if value is None
    else float(int(value * 10**digits + 0.5) / 10**digits),
}


class Widget:
    def __init__(self, usage):
        self.workflow = json.loads(WORKFLOW.read_text(encoding="utf-8"))
        self.scope = {"sources": {"usage": usage}}
        self.scope["transforms"] = {
            name: self.path(rule["from"].removeprefix("$.").split("."))
            for name, rule in self.workflow["transforms"].items()
        }

    def path(self, segments):
        value = self.scope[segments[0]]
        for segment in segments[1:]:
            value = value.get(segment) if isinstance(value, dict) else None
        return value

    def evaluate(self, node):
        if node[0] == "literal":
            return node[1]
        if node[0] == "path":
            return self.path(node[1])
        return FUNCTIONS[node[1]](*[self.evaluate(arg) for arg in node[2]])

    def expression(self, source):
        tokens = TOKEN.findall(source)
        value = self.evaluate(parse(tokens))
        assert not tokens, f"trailing {tokens} in {source}"
        return value

    def expand(self, node):
        if isinstance(node, str):
            whole = re.fullmatch(r"\$\{([^}]*)\}", node)
            if whole:
                return self.expression(whole[1])
            return re.sub(r"\$\{([^}]*)\}", lambda m: text(self.expression(m[1])), node)
        if isinstance(node, list):
            return [self.expand(item) for item in node]
        if not isinstance(node, dict):
            return node
        if "forEach" in node:
            rows = []
            for item in self.expression(node["forEach"]) or []:
                self.scope[node["as"]] = item
                rows.append(self.expand(node["template"]))
            return rows
        if "switch" in node:
            key = text(self.expand(node["switch"]))
            return self.expand(node["cases"].get(key, node["default"]))
        return {key: self.expand(value) for key, value in node.items()}


def account(*meters, remaining, uncertain=False):
    return {
        "provider": "claude",
        "name": "work",
        "email": None,
        "active": False,
        "cached": True,
        "uncertain": uncertain,
        "planLabel": None,
        "error": None,
        "notes": [],
        "meters": [{"label": "7d", "usedPct": used, "resetMs": reset} for used, reset in meters],
        "remainingPct": remaining,
    }


def render(*accounts, worst, uncertain=False):
    usage = {
        "accounts": list(accounts),
        "providerGroups": [{"provider": "claude", "title": "Claude", "accounts": list(accounts)}],
        "worstRemainingPct": worst,
        "worstRemainingUncertain": uncertain,
    }
    return Widget(usage)


def shown(widget):
    """The header, status label, card tones and (text, colour, bar, bar colour) of every meter."""
    view = widget.expand(widget.workflow["view"])
    header = view["children"][0]["children"][-1]
    cards = view["children"][1]["items"][0]["children"]
    meters = []
    for card in cards:
        grid = card["children"][-1]
        for meter in grid.get("items", []):
            _, value, bar = meter["children"]
            meters.append((value["text"], value["foreground"], bar["value"], bar["tint"]))
    return {
        "header": (header["text"], header["foreground"]),
        "status": widget.expand(widget.workflow["status"]["label"]),
        "cards": [card["tone"] for card in cards],
        "meters": meters,
    }


class UsageWidget(unittest.TestCase):
    def test_a_current_reading_is_shown_as_is(self):
        view = shown(render(account((25.0, NOW + HOUR), remaining=75.0), worst=75.0))
        self.assertEqual(view["header"], ("75% left", "good"))
        self.assertEqual(view["status"], "75%")
        self.assertEqual(view["cards"], ["good"])
        self.assertEqual(view["meters"], [("75% left", "good", 0.25, "good")])

    def test_a_missing_number_is_neutral_not_full_quota(self):
        for meters in [(), ((None, None),)]:
            view = shown(render(account(*meters, remaining=None), worst=None))
            self.assertEqual(view["header"], ("—", "secondary"))
            self.assertEqual(view["status"], "—")
            self.assertEqual(view["cards"], ["neutral"])
            self.assertEqual(view["meters"], [("—", "secondary", 0.0, "secondary")] * len(meters))

    def test_a_window_that_already_reset_is_neutral(self):
        for uncertain in (False, True):
            for reset in (NOW - HOUR, NOW):
                usage = account((100.0, reset), remaining=None, uncertain=uncertain)
                view = shown(render(usage, worst=None))
                self.assertEqual(view["cards"], ["neutral"])
                self.assertEqual(view["meters"], [("—", "secondary", 0.0, "secondary")])

    def test_rows_change_colour_where_the_card_and_header_do(self):
        for used, colour in [(70.0, "good"), (71.0, "warning"), (90.0, "warning"), (91.0, "danger")]:
            left = 100.0 - used
            view = shown(render(account((used, None), remaining=left), worst=left))
            self.assertEqual(view["header"][1], colour, used)
            self.assertEqual(view["cards"], [colour], used)
            self.assertEqual(view["meters"][0][1::2], (colour, colour), used)

    def test_an_uncertain_reading_is_approximate_and_amber(self):
        for used in (0.0, 100.0):
            left = 100.0 - used
            usage = account((used, NOW + HOUR), remaining=left, uncertain=True)
            view = shown(render(usage, worst=left, uncertain=True))
            self.assertEqual(view["header"], (f"~{left:.0f}% left", "warning"))
            self.assertEqual(view["status"], f"~{left:.0f}%")
            self.assertEqual(view["cards"], ["warning"])
            self.assertEqual(
                view["meters"], [(f"~{left:.0f}% left", "warning", used / 100, "warning")]
            )

    def test_the_header_is_red_while_a_confirmed_account_is_nearly_out(self):
        held = account((100.0, NOW + HOUR), remaining=0.0, uncertain=True)
        for left, colour in [(5.0, "danger"), (50.0, "warning")]:
            confirmed = account((100.0 - left, NOW + HOUR), remaining=left)
            widget = render(held, confirmed, worst=0.0, uncertain=True)
            widget.scope["sources"]["usage"]["worstConfirmedRemainingPct"] = left
            self.assertEqual(shown(widget)["header"], ("~0% left", colour))

    def test_an_older_cli_without_the_uncertain_fields_still_renders(self):
        usage = account((25.0, None), remaining=75.0)
        del usage["uncertain"]
        widget = render(usage, worst=75.0)
        del widget.scope["sources"]["usage"]["worstRemainingUncertain"]
        self.assertEqual(shown(widget)["header"], ("75% left", "good"))
        self.assertEqual(shown(widget)["meters"], [("75% left", "good", 0.25, "good")])


if __name__ == "__main__":
    unittest.main()
