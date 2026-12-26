#!/usr/bin/env python3
"""Fail-closed validator for the cloudflared ingress shape (ADDITIONAL_TESTS A6).

`tests/deployment_connectivity.sh` must reject every ingress rule that would
expose the gateway wrongly. A line-oriented regular expression cannot decide
that: a rule written with a YAML construct the expression does not model (a
folded block scalar `service: >-`, a flow mapping, an anchor) is silently
SKIPPED, and a skipped rule can never fail the gate - so a wildcard hostname or
a catch-all forward written that way used to pass.

This module parses the narrow YAML subset the shipped template uses (block
mappings, block sequences of mappings, plain or quoted scalars, comments) and
rejects every other construct with a message naming the line. A rule the gate
cannot parse is therefore a rule that FAILS the gate, never one that passes it.

Validated shape (per public hostname):
  * one `path: ^/metrics$` deny (`http_status:403`/`http_status:404`) BEFORE the
    hostname's forward rule,
  * one forward rule to exactly `http://localhost:8134` (the compose/tunnel
    target) with NO `path:` restriction (a path-limited forward would leave the
    protocol paths unserved),
  * no wildcard hostname, no catch-all forward, no wildcard/all-interfaces
    origin,
  * the forwarded hostnames are exactly the expected pair.

Usage:
    cloudflared_ingress_gate.py [--expect-host HOST]... CONFIG

With no `--expect-host`, the repo TEMPLATE is validated against the shipped
placeholders. Pass the pair twice to validate a substituted operator copy.
Exit status: 0 ok, 1 invalid, 2 usage or unreadable file.
"""

from __future__ import annotations

import argparse
import sys
from urllib.parse import urlsplit

TEMPLATE_HOST = "<GATEWAY_HOST>"
TEMPLATE_AUTODISCOVER_HOST = "autodiscover.<GATEWAY_MAIL_DOMAIN>"
METRICS_PATH = "^/metrics$"
DENY_SERVICES = ("http_status:403", "http_status:404")
TERMINAL_SERVICE = "http_status:404"
ENTRY_KEYS = ("hostname", "path", "service", "originRequest")
# `originRequest` options this gate models: none of them can change WHERE the
# request goes. cloudflared replaces the service with its bastion proxy when
# `originRequest.bastionMode` is true (`validateIngress` in ingress/ingress.go:
# `else if r.Service == ServiceBastion || cfg.BastionMode`), and `proxy*` routes
# the connection through another hop, so those - and anything this gate does not
# know - are rejected instead of being trusted to leave the target alone.
SAFE_ORIGIN_KEYS = frozenset(
    {
        "connectTimeout",
        "tlsTimeout",
        "tcpKeepAlive",
        "keepAliveConnections",
        "keepAliveTimeout",
        "noHappyEyeballs",
        "noTLSVerify",
        "httpHostHeader",
        "originServerName",
        "caPool",
        "disableChunkedEncoding",
        "http2Origin",
    }
)
MAX_CONFIG_BYTES = 1 << 20


class IngressError(Exception):
    """The file is outside the strict YAML subset, or a rule is unsafe."""


def _strip_comment(lineno: int, raw: str) -> str:
    """Drop a YAML comment, honouring quotes (a `#` needs leading whitespace)."""
    out: list[str] = []
    quote = ""
    index = 0
    while index < len(raw):
        char = raw[index]
        if quote:
            out.append(char)
            if char == quote:
                if quote == "'" and raw[index + 1 : index + 2] == "'":
                    out.append("'")
                    index += 2
                    continue
                quote = ""
            index += 1
            continue
        if char in ("'", '"'):
            quote = char
        elif char == "#" and (index == 0 or raw[index - 1] in " \t"):
            break
        out.append(char)
        index += 1
    if quote:
        raise IngressError(f"line {lineno}: unterminated quoted scalar")
    return "".join(out).rstrip(" \t")


def _tokens(text: str) -> list[tuple[int, int, str]]:
    """Return (line number, indent, stripped text) for every content line."""
    tokens: list[tuple[int, int, str]] = []
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = _strip_comment(lineno, raw)
        if not line.strip(" \t"):
            continue
        remainder = line.lstrip(" ")
        if remainder[:1] == "\t":
            raise IngressError(f"line {lineno}: tab indentation is not valid YAML")
        if remainder.startswith(("---", "...")) and (
            len(remainder) == 3 or remainder[3] in " \t"
        ):
            raise IngressError(f"line {lineno}: multiple YAML documents are not supported")
        tokens.append((lineno, len(line) - len(remainder), remainder.strip(" \t")))
    return tokens


# cloudflared decodes the file into `configFileSettings`
# (`Configuration` inline + `Settings map[string]interface{}` inline), and
# `Configuration` types these two keys as STRUCTS. A scalar for either one fails
# that decode ("cannot unmarshal !!bool into config.OriginRequestConfig"), while
# every other top-level key lands in the untyped `Settings` map and is ignored.
STRUCT_KEYS = ("originRequest", "warp-routing")


def _split_key(lineno: int, text: str) -> tuple[str, str]:
    if text[:1] in ("{", "["):
        raise IngressError(f"line {lineno}: flow collections are not supported")
    key, separator, value = text.partition(":")
    if not separator or not key or key != key.strip(" \t") or any(c in key for c in " \t"):
        raise IngressError(f"line {lineno}: expected `key: value`, got {text!r}")
    if value and value[0] not in " \t":
        # A YAML key ends at `: ` or at a colon that ends the line. Without that
        # separation `hostname:calendar.test` is ONE plain scalar, which the
        # connector's yaml.v3 rejects where it expects a mapping - so accepting it
        # here would pass a file cloudflared cannot load.
        raise IngressError(
            f"line {lineno}: expected `key: value` with a space after the colon,"
            f" got {text!r}"
        )
    return key, value.strip(" \t")


def _scalar(lineno: int, value: str) -> str:
    if value[:1] in ("|", ">"):
        raise IngressError(
            f"line {lineno}: block scalar ({value[:1]!r}) is not supported - write the"
            " value as a plain or quoted scalar so the gate validates it"
        )
    if value[:1] in ("{", "["):
        raise IngressError(f"line {lineno}: flow collections are not supported")
    if value[:1] in ("&", "!"):
        raise IngressError(f"line {lineno}: anchors and tags are not supported")
    if value[:1] in ("'", '"'):
        if len(value) < 2 or value[-1] != value[0]:
            raise IngressError(f"line {lineno}: unterminated quoted scalar")
        inner = value[1:-1]
        # YAML escapes would let a value mean something other than what this
        # gate reads (`"\x68ttp://..."` is `http://...` to cloudflared).
        if "\\" in value[0] + inner:
            raise IngressError(
                f"line {lineno}: quoted escapes are not supported - write the plain"
                " value so the gate validates exactly what the connector reads"
            )
        if value[0] == "'" and "''" in inner:
            raise IngressError(
                f"line {lineno}: quoted '' escapes are not supported - write the"
                " plain value so the gate validates exactly what the connector reads"
            )
        return inner
    return value


def _new_entry(lineno: int, text: str) -> dict[str, object]:
    """Start an entry from the text after `- `."""
    key, value = _split_key(lineno, text)
    if key not in ENTRY_KEYS:
        raise IngressError(f"line {lineno}: unsupported ingress key {key!r}")
    if not value:
        raise IngressError(f"line {lineno}: ingress key {key!r} must be a scalar")
    if key == "originRequest":
        # cloudflared declares `OriginRequest` as a struct: a scalar (`false`) or a
        # flow mapping fails to decode there, so the gate must refuse it too.
        raise IngressError(
            f"line {lineno}: originRequest must be a block mapping of options,"
            f" got {value!r}"
        )
    return {key: _scalar(lineno, value)}


def parse(text: str) -> list[dict[str, object]]:
    """Parse the document and return the `ingress` sequence."""
    tokens = _tokens(text)
    entries: list[dict[str, object]] = []
    index = 0
    saw_ingress = False
    sequence_indent: int | None = None
    while index < len(tokens):
        lineno, indent, token = tokens[index]
        if indent != 0:
            raise IngressError(f"line {lineno}: unexpected indentation at top level")
        key, value = _split_key(lineno, token)
        if key != "ingress":
            if not value:
                raise IngressError(f"line {lineno}: unsupported nested mapping {key!r}")
            if key in STRUCT_KEYS:
                # A top-level `originRequest`/`warp-routing` is decoded into a
                # struct, so a scalar refuses the whole document.
                raise IngressError(
                    f"line {lineno}: {key} must be a block mapping of options,"
                    f" got {value!r}"
                )
            _scalar(lineno, value)
            index += 1
            continue
        if value:
            raise IngressError(f"line {lineno}: `ingress` must be a block sequence")
        if saw_ingress:
            raise IngressError(f"line {lineno}: duplicate `ingress` key")
        saw_ingress = True
        index += 1
        while index < len(tokens) and tokens[index][1] > 0:
            item_lineno, item_indent, item_text = tokens[index]
            if sequence_indent is None:
                sequence_indent = item_indent
            if item_indent != sequence_indent:
                raise IngressError(f"line {item_lineno}: inconsistent sequence indentation")
            if not item_text.startswith("-"):
                raise IngressError(
                    f"line {item_lineno}: every ingress entry must be a `- ` sequence item"
                )
            first = item_text[2:].strip(" \t")
            if not item_text.startswith("- ") or not first:
                raise IngressError(
                    f"line {item_lineno}: an ingress entry must be a non-empty mapping"
                )
            entry = _new_entry(item_lineno, first)
            index += 1
            key_indent = item_indent + 2
            while index < len(tokens) and tokens[index][1] > item_indent:
                field_lineno, field_indent, field_text = tokens[index]
                if field_indent < key_indent:
                    raise IngressError(f"line {field_lineno}: unexpected indentation")
                if field_indent > key_indent:
                    raise IngressError(
                        f"line {field_lineno}: unexpected nesting under an ingress entry"
                    )
                field, field_value = _split_key(field_lineno, field_text)
                if field not in ENTRY_KEYS:
                    raise IngressError(
                        f"line {field_lineno}: unsupported ingress key {field!r}"
                    )
                if field in entry:
                    raise IngressError(f"line {field_lineno}: duplicate key {field!r}")
                if field_value and field == "originRequest":
                    # Same rule as in `_new_entry`: a scalar `originRequest` is not
                    # a mapping cloudflared can decode, and skipping the allowlist
                    # because there is "no inline value" was exactly the hole.
                    raise IngressError(
                        f"line {field_lineno}: originRequest must be a block mapping"
                        f" of options, got {field_value!r}"
                    )
                if not field_value:
                    if field != "originRequest":
                        raise IngressError(
                            f"line {field_lineno}: ingress key {field!r} must be a scalar"
                        )
                    index += 1
                    origin: dict[str, str] = {}
                    origin_indent: int | None = None
                    while index < len(tokens) and tokens[index][1] > key_indent:
                        sub_lineno, sub_indent, sub_text = tokens[index]
                        if origin_indent is None:
                            origin_indent = sub_indent
                        if sub_indent != origin_indent:
                            raise IngressError(
                                f"line {sub_lineno}: unsupported nesting under originRequest"
                            )
                        sub_key, sub_value = _split_key(sub_lineno, sub_text)
                        if not sub_value:
                            raise IngressError(
                                f"line {sub_lineno}: originRequest.{sub_key} must be a scalar"
                            )
                        if sub_key not in SAFE_ORIGIN_KEYS:
                            raise IngressError(
                                f"line {sub_lineno}: originRequest.{sub_key} can change the"
                                " origin service (or is not modelled); only options that"
                                " cannot redirect the request are accepted"
                            )
                        if sub_key in origin:
                            raise IngressError(
                                f"line {sub_lineno}: duplicate key {sub_key!r}"
                            )
                        origin[sub_key] = _scalar(sub_lineno, sub_value)
                        index += 1
                    entry["originRequest"] = origin
                    continue
                entry[field] = _scalar(field_lineno, field_value)
                index += 1
            entries.append(entry)
    if not saw_ingress:
        raise IngressError("no top-level `ingress` key")
    return entries


def exact_origin(service: str) -> bool:
    """True only for the exact compose/tunnel target `http://localhost:8134`."""
    if any(ord(char) < 0x20 or ord(char) == 0x7F for char in service):
        # `urlsplit` deletes tabs and newlines before parsing, so
        # `http://local\thost:8134` would be read as the canonical target here
        # while Go's `net/url` (which cloudflared uses) rejects the control
        # character outright. Compare the raw value, not the normalised one.
        return False
    try:
        parts = urlsplit(service)
        port = parts.port
    except ValueError:
        # A malformed port (e.g. `localhost:notaport`) is not an exact origin.
        return False
    return (
        parts.scheme == "http"
        and parts.hostname == "localhost"
        and port == 8134
        and parts.path == ""
        and not parts.query
        and not parts.fragment
    )


def validate(
    entries: list[dict[str, object]], expected_hosts: set[str]
) -> list[str]:
    """Return every problem found in the parsed ingress rules."""
    problems: list[str] = []
    forwarded: set[str] = set()
    denied: set[str] = set()
    catchalls: list[int] = []
    for position, entry in enumerate(entries):
        service = entry.get("service")
        if not isinstance(service, str):
            problems.append(f"ingress entry without a service: {entry}")
            continue
        host = entry.get("hostname")
        path = entry.get("path")
        if any(marker in service for marker in ("*", "0.0.0.0", "[::]")):
            problems.append("wildcard/all-interfaces origin: " + service)
            continue
        if service.startswith(("http://", "https://")):
            if not isinstance(host, str) or not host:
                # A forward rule with no hostname is a catch-all: it serves every
                # unlisted hostname, i.e. wildcard exposure.
                problems.append("catch-all forward rule (no hostname): " + service)
            elif "*" in host:
                problems.append("wildcard hostname: " + host)
            elif path is not None:
                problems.append(
                    f"{host} forward is restricted to path {path!r}; the tunnel must"
                    " forward EVERY path of the hostname"
                )
            elif not exact_origin(service):
                problems.append(host + " -> " + service)
            elif host not in denied:
                # The /metrics deny must precede the forward rule for this host.
                problems.append(host + " forwards before its ^/metrics$ deny rule")
            else:
                forwarded.add(host)
        elif path == METRICS_PATH:
            if not isinstance(host, str) or not host:
                problems.append("^/metrics$ deny rule has no hostname")
            elif service not in DENY_SERVICES:
                problems.append(host + " /metrics is not denied (service: " + service + ")")
            else:
                denied.add(host)
        elif service == TERMINAL_SERVICE:
            if isinstance(host, str) and host:
                # cloudflared uses the first matching rule, so a hostname-wide
                # status rule makes the forward below it unreachable.
                problems.append(
                    host + " status rule (service: " + service + ") shadows its"
                    " forward rule: cloudflared uses the FIRST match, so this"
                    " hostname never reaches the gateway"
                )
            elif path is not None:
                problems.append(
                    f"unsupported status rule path {path!r}: only the {METRICS_PATH}"
                    " deny is validated by this gate"
                )
            else:
                catchalls.append(position)
        elif path is not None:
            problems.append(
                f"unsupported ingress path {path!r}: only the {METRICS_PATH} deny is"
                " validated by this gate"
            )
        else:
            # Anything else (a `tcp://`/`unix:` socket, a scheme this gate does not
            # model, an upper-case `HTTP://` origin) would be a rule the gate
            # cannot judge, so it is rejected instead of skipped.
            problems.append(
                "unsupported ingress service (only http(s) forwards, the "
                + METRICS_PATH
                + " deny and the terminal "
                + TERMINAL_SERVICE
                + " are allowed): "
                + service
            )
    if catchalls != [len(entries) - 1]:
        problems.append(
            "the ingress sequence must END with exactly one hostname-less "
            + TERMINAL_SERVICE
            + " catch-all (found it at position "
            + (", ".join(str(p + 1) for p in catchalls) or "<nowhere>")
            + " of "
            + str(len(entries))
            + "): every rule after the catch-all is dead, and without it an"
            " unlisted hostname has no terminal rule"
        )
    if forwarded != expected_hosts:
        problems.append(
            "forwarded hostnames ("
            + (", ".join(sorted(forwarded)) or "<none>")
            + ") must be exactly the expected pair ("
            + ", ".join(sorted(expected_hosts))
            + ")"
        )
    if denied != forwarded:
        problems.append(
            "every forwarded hostname must also deny ^/metrics$ (forwarded="
            + (", ".join(sorted(forwarded)) or "<none>")
            + "; denied="
            + (", ".join(sorted(denied)) or "<none>")
            + ")"
        )
    return problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Fail-closed cloudflared ingress validator (ADDITIONAL_TESTS A6)."
    )
    parser.add_argument("config", help="cloudflared config.yml to validate")
    parser.add_argument(
        "--expect-host",
        action="append",
        default=[],
        metavar="HOST",
        help="expected forwarded hostname; pass TWICE for a substituted config",
    )
    args = parser.parse_args(argv)
    if len(args.expect_host) not in (0, 2):
        print(
            "::error::--expect-host must be omitted (validate the template) or given"
            " twice (validate a substituted deployment config)",
            file=sys.stderr,
        )
        return 2
    expected_hosts = (
        set(args.expect_host)
        if args.expect_host
        else {TEMPLATE_HOST, TEMPLATE_AUTODISCOVER_HOST}
    )
    try:
        with open(args.config, "rb") as handle:
            # The limit is BYTES: decoding first and measuring characters would let
            # a file of multibyte characters exceed it and still pass.
            raw = handle.read(MAX_CONFIG_BYTES + 1)
    except OSError as error:
        print(f"::error::cannot read {args.config}: {error}", file=sys.stderr)
        return 2
    if len(raw) > MAX_CONFIG_BYTES:
        print(
            f"::error::{args.config} is larger than {MAX_CONFIG_BYTES} bytes",
            file=sys.stderr,
        )
        return 2
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as error:
        print(f"::error::{args.config} is not UTF-8: {error}", file=sys.stderr)
        return 2
    try:
        entries = parse(text)
    except IngressError as error:
        print(f"::error::{args.config}: {error}", file=sys.stderr)
        return 1
    problems = validate(entries, expected_hosts)
    if problems:
        print(
            "::error::cloudflared ingress is not the exact loopback + deny shape: "
            + "; ".join(problems),
            file=sys.stderr,
        )
        return 1
    print(
        "cloudflared ingress OK: "
        + ", ".join(sorted(expected_hosts))
        + " -> http://localhost:8134, ^/metrics$ denied first, no path-limited"
        " forward, no wildcard/catch-all rule"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
