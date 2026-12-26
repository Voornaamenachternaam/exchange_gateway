"""Unit tests for the fail-closed cloudflared ingress gate (A6).

Every mutation here is a rule the gate MUST reject; each one used to pass the
line-regex parser. Run with:
    python3 -m unittest discover -s tests -p 'cloudflared_ingress_gate_tests.py'
"""

import contextlib
import io
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import cloudflared_ingress_gate as gate

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
TEMPLATE = (REPO_ROOT / "cloudflared" / "config.yml").read_text(encoding="utf-8")
TEMPLATE_HOSTS = {gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST}
DEPLOY_HOSTS = {"calendar.acme.test", "autodiscover.acme.test"}

CATCH_ALL = "  # Catch-all"


def substituted() -> str:
    return TEMPLATE.replace("<GATEWAY_HOST>", "calendar.acme.test").replace(
        "<GATEWAY_MAIL_DOMAIN>", "acme.test"
    )


def render(entries) -> str:
    """Render ingress entries in the strict block-mapping subset the gate accepts."""
    lines = ["ingress:"]
    for entry in entries:
        for position, (key, value) in enumerate(entry):
            prefix = "  - " if position == 0 else "    "
            lines.append(f"{prefix}{key}: {value}")
    return "\n".join(lines) + "\n"


def deny(host):
    return [("hostname", host), ("path", "^/metrics$"), ("service", "http_status:404")]


def forward(host, service="http://localhost:8134"):
    return [("hostname", host), ("service", service)]


def canonical(**overrides) -> str:
    """The exact shipped shape, with per-host entries overrideable by keyword."""
    a, d = gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST
    entries = []
    for host in (a, d):
        entries.extend(overrides.get(host, [deny(host), forward(host)]))
    return render(entries + [[("service", "http_status:404")]])


def problems(text: str, expected=TEMPLATE_HOSTS):
    return gate.validate(gate.parse(text), set(expected))


def parse_error(text: str) -> str:
    try:
        gate.parse(text)
    except gate.IngressError as error:
        return str(error)
    raise AssertionError("parse() accepted a config outside the strict YAML subset")


class ShippedTemplateTest(unittest.TestCase):
    def test_shipped_template_passes_in_template_mode(self):
        self.assertEqual(problems(TEMPLATE), [])

    def test_shipped_template_fails_when_a_deployment_pair_is_expected(self):
        self.assertTrue(problems(TEMPLATE, DEPLOY_HOSTS))

    def test_substituted_copy_passes_with_the_configured_pair(self):
        self.assertEqual(problems(substituted(), DEPLOY_HOSTS), [])

    def test_substituted_copy_fails_without_the_configured_pair(self):
        self.assertTrue(problems(substituted()))


class UnparsedRuleCannotPassTest(unittest.TestCase):
    """A YAML shape the gate cannot model must FAIL, never be skipped."""

    def test_folded_block_scalar_service_fails_closed(self):
        rule = (
            '  - hostname: "*.audit.invalid"\n'
            "    service: >-\n"
            "      http://localhost:8134\n"
        )
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("block scalar", message)

    def test_folded_block_scalar_on_the_next_line_fails_closed(self):
        rule = "  - hostname: audit.invalid\n    service:\n      >-\n      http://localhost:8134\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("must be a scalar", message)

    def test_flow_mapping_fails_closed(self):
        rule = "  - {hostname: audit.invalid, service: http://localhost:8134}\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("flow collections are not supported", message)

    def test_anchor_fails_closed(self):
        rule = "  - hostname: audit.invalid\n    service: &fwd http://localhost:8134\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("anchors", message)

    def test_tab_indentation_fails_closed(self):
        rule = "  - hostname: audit.invalid\n    service: http://localhost:8134\n"
        text = TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL).replace(
            "  - hostname: autodiscover", "\t- hostname: autodiscover"
        )
        self.assertIn("tab indentation", parse_error(text))

    def test_duplicate_entry_key_fails_closed(self):
        rule = "  - hostname: audit.invalid\n    hostname: audit2.invalid\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("duplicate key", message)

    def test_unsupported_entry_key_fails_closed(self):
        rule = "  - hostname: audit.invalid\n    origin: http://localhost:8134\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("unsupported ingress key", message)

    def test_multiple_documents_fail_closed(self):
        self.assertIn("multiple YAML documents", parse_error(TEMPLATE + "\n---\n"))

    def test_a_mapping_without_a_space_after_the_colon_fails_closed(self):
        # Catches: `hostname:calendar.acme.test` read as key+value. yaml.v3 sees
        # ONE plain scalar there and refuses the document, so the gate accepted a
        # file the connector cannot load.
        rule = "  - hostname:audit.invalid\n    service: http://localhost:8134\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("space after the colon", message)

    def test_a_canonical_value_containing_a_colon_still_parses(self):
        # The rule above must not reject `service: http_status:404`, whose value
        # contains a colon after the separating space.
        self.assertEqual(problems(TEMPLATE), [])

    def test_a_scalar_origin_request_fails_closed(self):
        # Catches: `originRequest: false` skipped the allowlist (it only ran when
        # the key had NO inline value) although cloudflared cannot decode a scalar
        # into its OriginRequest struct.
        rule = (
            "  - hostname: audit.invalid\n"
            "    service: http://localhost:8134\n"
            "    originRequest: false\n"
        )
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("originRequest must be a block mapping", message)

    def test_a_scalar_origin_request_as_the_first_key_fails_closed(self):
        rule = "  - originRequest: false\n"
        message = parse_error(TEMPLATE.replace(CATCH_ALL, rule + CATCH_ALL))
        self.assertIn("originRequest must be a block mapping", message)


class RuleShapeTest(unittest.TestCase):
    def test_unexpected_forward_hostname_is_rejected(self):
        text = (
            TEMPLATE.replace("<GATEWAY_HOST>", "a.unrelated.test")
            .replace("autodiscover.<GATEWAY_MAIL_DOMAIN>", "b.unrelated.test")
        )
        found = problems(text)
        self.assertTrue(any("must be exactly the expected pair" in p for p in found), found)

    def test_path_limited_forward_is_rejected(self):
        host = gate.TEMPLATE_HOST
        text = canonical(
            **{host: [deny(host), [("hostname", host), ("path", "^/health"),
                                   ("service", "http://localhost:8134")]]}
        )
        found = problems(text)
        self.assertTrue(any("restricted to path" in p for p in found), found)

    def test_canonical_synthetic_shape_is_accepted(self):
        self.assertEqual(problems(canonical()), [])

    def test_metrics_deny_after_the_forward_is_rejected(self):
        host = gate.TEMPLATE_HOST
        text = canonical(**{host: [forward(host), deny(host)]})
        found = problems(text)
        self.assertTrue(any("forwards before its ^/metrics$ deny rule" in p for p in found), found)

    def test_metrics_deny_that_forwards_is_rejected(self):
        host = gate.TEMPLATE_HOST
        text = canonical(
            **{host: [[("hostname", host), ("path", "^/metrics$"),
                      ("service", "http://localhost:8134")], forward(host)]}
        )
        found = problems(text)
        self.assertTrue(any("restricted to path" in p for p in found), found)

    def test_metrics_deny_with_a_wrong_service_is_rejected(self):
        text = TEMPLATE.replace(
            "    path: ^/metrics$\n    service: http_status:404\n"
            "  - hostname: <GATEWAY_HOST>",
            "    path: ^/metrics$\n    service: http_status:200\n"
            "  - hostname: <GATEWAY_HOST>",
        )
        self.assertNotEqual(text, TEMPLATE)
        found = problems(text)
        self.assertTrue(any("is not denied" in p for p in found), found)

    def test_catch_all_forward_is_rejected(self):
        text = TEMPLATE.replace(
            "  - service: http_status:404", "  - service: http://localhost:8134"
        )
        found = problems(text)
        self.assertTrue(any("catch-all forward rule" in p for p in found), found)

    def test_wildcard_hostname_is_rejected(self):
        text = TEMPLATE.replace("<GATEWAY_HOST>", "*.<GATEWAY_MAIL_DOMAIN>")
        found = problems(text)
        self.assertTrue(any("wildcard hostname" in p for p in found), found)

    def test_wildcard_origin_is_rejected(self):
        text = TEMPLATE.replace(
            "    service: http://localhost:8134", "    service: http://0.0.0.0:8134"
        )
        found = problems(text)
        self.assertTrue(any("wildcard/all-interfaces origin" in p for p in found), found)

    def test_missing_metrics_deny_for_one_host_is_rejected(self):
        host = gate.TEMPLATE_HOST
        text = canonical(**{host: [forward(host)]})
        found = problems(text)
        self.assertTrue(
            any(
                "forwards before its ^/metrics$ deny rule" in p
                or "must also deny ^/metrics$" in p
                for p in found
            ),
            found,
        )

    def test_missing_ingress_key_fails(self):
        self.assertIn("no top-level `ingress` key", parse_error("tunnel: abc\n"))

    def test_quoted_scalars_and_inline_comments_parse(self):
        text = (
            "ingress:\n"
            "  - hostname: '<GATEWAY_HOST>'   # the canonical host\n"
            '    service: "http://localhost:8134"\n'
            "  - hostname: 'autodiscover.<GATEWAY_MAIL_DOMAIN>'\n"
            "    path: '^/metrics$'\n"
            "    service: http_status:404\n"
            "  - hostname: '<GATEWAY_HOST>'\n"
            "    path: '^/metrics$'\n"
            "    service: http_status:404\n"
        )
        # The deny must precede the forward for each host.
        self.assertTrue(problems(text))
        text = (
            "ingress:\n"
            "  - hostname: '<GATEWAY_HOST>'\n"
            "    path: '^/metrics$'\n"
            "    service: http_status:404\n"
            "  - hostname: '<GATEWAY_HOST>'\n"
            '    service: "http://localhost:8134"  # inline comment\n'
            "  - hostname: 'autodiscover.<GATEWAY_MAIL_DOMAIN>'\n"
            "    path: '^/metrics$'\n"
            "    service: http_status:404\n"
            "  - hostname: 'autodiscover.<GATEWAY_MAIL_DOMAIN>'\n"
            "    service: 'http://localhost:8134'\n"
            "    originRequest:\n"
            "      noTLSVerify: false\n"
            "      httpHostHeader: '<GATEWAY_MAIL_DOMAIN>'\n"
            "  - service: http_status:404\n"
        )
        self.assertEqual(problems(text), [])


class UnclassifiedServiceTest(unittest.TestCase):
    """A rule the gate cannot model must be rejected, never skipped."""

    def test_an_extra_unclassified_service_is_rejected(self):
        # Catches: a pathless `tcp://`/`unix:`/`HTTP://` service fell through the
        # HTTP branch and was never looked at again, so the file passed.
        a, d = gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST
        entries = [deny(a), forward(a), deny(d), forward(d)]
        entries.append([("hostname", "evil.test"), ("service", "tcp://localhost:22")])
        entries.append([("service", "http_status:404")])
        found = problems(render(entries))
        self.assertTrue(any("unsupported ingress service" in p for p in found), found)

    def test_an_upper_case_scheme_service_is_rejected(self):
        # Catches: `HTTP://localhost:8134` starts with no lower-case scheme, so the
        # case-sensitive prefix test skipped it entirely.
        a, d = gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST
        entries = [deny(a), forward(a), deny(d), forward(d)]
        entries.append([("hostname", "evil.test"), ("service", "HTTP://localhost:8134")])
        entries.append([("service", "http_status:404")])
        found = problems(render(entries))
        self.assertTrue(any("HTTP://localhost:8134" in p for p in found), found)

    def test_a_quoted_escape_is_rejected_instead_of_read_literally(self):
        # Catches: "\\x68ttp://..." is `http://...` to cloudflared but literal text
        # to this parser, so the rule it names was never validated.
        text = canonical().replace(
            "service: http://localhost:8134",
            'service: "\\\\x68ttp://localhost:8134"',
            1,
        )
        self.assertIn("quoted escapes are not supported", parse_error(text))


class TerminalRuleTest(unittest.TestCase):
    """cloudflared uses the FIRST matching rule, so order and the terminal deny matter."""

    def test_a_hostname_wide_status_rule_is_rejected(self):
        # Catches: `http_status:404` for a required hostname was skipped by the loop
        # and shadowed the forward below it, so a validated host answered 404.
        a, d = gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST
        text = canonical(
            **{a: [deny(a), [("hostname", a), ("service", "http_status:404")], forward(a)]}
        )
        found = problems(text)
        self.assertTrue(any("shadows its forward rule" in p for p in found), found)

    def test_a_missing_terminal_catch_all_is_rejected(self):
        # Catches: the gate never required the terminal rule the template ships.
        text = canonical().replace("  - service: http_status:404\n", "")
        found = problems(text)
        self.assertTrue(any("must END with exactly one" in p for p in found), found)

    def test_a_terminal_catch_all_before_the_end_is_rejected(self):
        # Catches: a catch-all anywhere but last makes every later rule dead.
        a, d = gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST
        entries = [[("service", "http_status:404")], deny(a), forward(a), deny(d), forward(d)]
        found = problems(render(entries))
        self.assertTrue(any("must END with exactly one" in p for p in found), found)

    def test_two_terminal_catch_alls_are_rejected(self):
        found = problems(canonical() + "  - service: http_status:404\n")
        self.assertTrue(any("must END with exactly one" in p for p in found), found)


class ExactOriginTest(unittest.TestCase):
    def test_exact_origin_accepts_the_tunnel_target(self):
        self.assertTrue(gate.exact_origin("http://localhost:8134"))

    def test_exact_origin_rejects_a_trailing_slash(self):
        # Catches: accepting `http://localhost:8134/`, which cloudflared refuses
        # (`u.Path != ""` in ingress/ingress.go validateIngress), so the gate
        # would call a config valid that the connector cannot load.
        self.assertFalse(gate.exact_origin("http://localhost:8134/"))

    def test_exact_origin_rejects_a_control_character_in_the_service(self):
        # Catches: `urlsplit` deleting a tab before parsing, so
        # `http://local\thost:8134` was read as the canonical target although Go's
        # net/url (what cloudflared uses) rejects it.
        for service in (
            "http://local\thost:8134",
            "http://localhost:8134\n",
            "http://localhost:8134\r",
            "http://localhost:8134\x7f",
        ):
            with self.subTest(service=service):
                self.assertFalse(gate.exact_origin(service))

    def test_exact_origin_rejects_every_other_origin(self):
        for service in (
            "https://localhost:8134",
            "http://127.0.0.1:8134",
            "http://localhost:18134",
            "http://localhost:8134#frag",
            "http://localhost:8134?x=1",
            "http://localhost:8134/health",
            "http://localhost:notaport",
        ):
            with self.subTest(service=service):
                self.assertFalse(gate.exact_origin(service))


class OriginRequestTest(unittest.TestCase):
    def test_the_shipped_options_are_accepted(self):
        # Catches: a gate so strict that the template it ships cannot pass.
        self.assertEqual(problems(TEMPLATE), [])

    def test_bastion_mode_is_rejected(self):
        # Catches: `originRequest.bastionMode: true`, which cloudflared turns into
        # its bastion proxy service (`cfg.BastionMode` in ingress/ingress.go
        # validateIngress), so the forward no longer reaches http://localhost:8134.
        a, d = gate.TEMPLATE_HOST, gate.TEMPLATE_AUTODISCOVER_HOST
        text = (
            "ingress:\n"
            f"  - hostname: {a}\n    path: ^/metrics$\n    service: http_status:404\n"
            f"  - hostname: {a}\n    service: http://localhost:8134\n"
            "    originRequest:\n      bastionMode: true\n"
            f"  - hostname: {d}\n    path: ^/metrics$\n    service: http_status:404\n"
            f"  - hostname: {d}\n    service: http://localhost:8134\n"
            "  - service: http_status:404\n"
        )
        self.assertIn("originRequest.bastionMode", parse_error(text))

    def test_an_unmodelled_origin_option_is_rejected(self):
        # Catches: an originRequest key this gate does not model (e.g. a proxy
        # hop) being trusted to leave the destination alone.
        text = TEMPLATE.replace("      connectTimeout: 30s\n", "      proxyAddress: 10.0.0.9\n", 1)
        self.assertIn("originRequest.proxyAddress", parse_error(text))


class WhitespaceTest(unittest.TestCase):
    def test_a_no_break_space_does_not_make_a_deny_exact(self):
        # Catches: `str.strip()` removing U+00A0, so `path: ^/metrics$` + NBSP was
        # read as the exact deny while cloudflared keeps the NBSP and never matches
        # /metrics - the path-less forward below it would then serve the surface.
        text = TEMPLATE.replace("    path: ^/metrics$\n", "    path: ^/metrics$\u00a0\n", 1)
        found = problems(text)
        self.assertTrue(any("forwards before its ^/metrics$ deny rule" in p for p in found), found)


class MainExitCodeTest(unittest.TestCase):
    def run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = gate.main(argv)
        return code, out.getvalue(), err.getvalue()

    def write(self, text: str) -> str:
        handle = tempfile.NamedTemporaryFile("w", suffix=".yml", delete=False)
        handle.write(text)
        handle.close()
        self.addCleanup(pathlib.Path(handle.name).unlink)
        return handle.name

    def write_bytes(self, data: bytes) -> str:
        handle = tempfile.NamedTemporaryFile("wb", suffix=".yml", delete=False)
        handle.write(data)
        handle.close()
        self.addCleanup(pathlib.Path(handle.name).unlink)
        return handle.name

    def test_valid_template_returns_zero(self):
        code, out, _ = self.run_main([str(REPO_ROOT / "cloudflared" / "config.yml")])
        self.assertEqual(code, 0)
        self.assertIn("cloudflared ingress OK", out)

    def test_invalid_rule_returns_one(self):
        path = self.write(TEMPLATE.replace("<GATEWAY_HOST>", "*.bad.test"))
        code, _, err = self.run_main([path])
        self.assertEqual(code, 1)
        self.assertIn("wildcard hostname", err)

    def test_unparsable_yaml_returns_one(self):
        path = self.write(TEMPLATE.replace(CATCH_ALL, "  - service: >-\n      x\n" + CATCH_ALL))
        code, _, err = self.run_main([path])
        self.assertEqual(code, 1)
        self.assertIn("block scalar", err)

    def test_missing_file_returns_two(self):
        code, _, err = self.run_main([str(REPO_ROOT / "cloudflared" / "absent.yml")])
        self.assertEqual(code, 2)
        self.assertIn("cannot read", err)

    def test_partial_expect_host_pair_is_a_usage_error(self):
        code, _, err = self.run_main(
            [str(REPO_ROOT / "cloudflared" / "config.yml"), "--expect-host", "calendar.acme.test"]
        )
        self.assertEqual(code, 2)
        self.assertIn("given twice", err)

    def test_expect_host_pair_selects_deployment_mode(self):
        path = self.write(substituted())
        code, _, _ = self.run_main(
            [
                path,
                "--expect-host",
                "calendar.acme.test",
                "--expect-host",
                "autodiscover.acme.test",
            ]
        )
        self.assertEqual(code, 0)

    def test_config_size_boundary_is_exact_and_one_past(self):
        # The limit is BYTES, so the boundary is built in bytes: the shipped
        # template contains non-ASCII characters, and a character-counted file of
        # "exactly MAX" is larger than MAX on disk.
        base = (TEMPLATE + "\n# ").encode("utf-8")
        exact = base + b"x" * (gate.MAX_CONFIG_BYTES - len(base))
        self.assertEqual(len(exact), gate.MAX_CONFIG_BYTES)
        self.assertEqual(self.run_main([self.write_bytes(exact)])[0], 0)
        self.assertEqual(self.run_main([self.write_bytes(exact + b"x")])[0], 2)

    def test_a_top_level_origin_request_scalar_is_refused(self):
        # Catches: cloudflared decodes `Configuration.OriginRequest` as a STRUCT, so
        # `originRequest: false` at the top level refuses the whole document; the
        # gate used to ignore every non-`ingress` scalar.
        text = "originRequest: false\n" + TEMPLATE
        self.assertIn("originRequest must be a block mapping", parse_error(text))

    def test_a_top_level_warp_routing_scalar_is_refused(self):
        # Catches: the same struct-typed key on the other field.
        text = "warp-routing: true\n" + TEMPLATE
        self.assertIn("warp-routing must be a block mapping", parse_error(text))

    def test_an_unmodelled_top_level_scalar_is_still_ignored(self):
        # Catches: over-rejecting `credentials-file`, which cloudflared collects in
        # its untyped inline `Settings` map rather than in `Configuration`.
        text = "credentials-file: /etc/cloudflared/tunnel.json\n" + TEMPLATE
        self.assertEqual(problems(text), [])

    def test_a_multibyte_config_over_the_byte_limit_is_refused(self):
        # Catches: measuring characters instead of bytes - the file is below MAX
        # characters and above MAX bytes, which the old `len(text)` check accepted.
        base = (TEMPLATE + "\n# ").encode("utf-8")
        data = base + "\u00e9".encode("utf-8") * ((gate.MAX_CONFIG_BYTES - len(base)) // 2 + 1)
        self.assertLess(len(data.decode("utf-8")), gate.MAX_CONFIG_BYTES)
        self.assertGreater(len(data), gate.MAX_CONFIG_BYTES)
        self.assertEqual(self.run_main([self.write_bytes(data)])[0], 2)

    def test_a_non_utf8_config_is_refused(self):
        # Catches: decoding errors escaping as a traceback instead of exit 2.
        data = (TEMPLATE + "\n# ").encode("utf-8") + b"\xff\xfe"
        self.assertEqual(self.run_main([self.write_bytes(data)])[0], 2)


if __name__ == "__main__":
    unittest.main()
