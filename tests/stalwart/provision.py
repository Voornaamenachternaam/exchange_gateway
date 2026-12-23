#!/usr/bin/env python3
"""Provision a throwaway Stalwart v1.1.0 account for the live contract suite.

This runs against a Stalwart server in *recovery mode* (the management API is
open on the plain-HTTP listener) and creates exactly the objects the gateway's
live tests need:

  * a Domain (`--domain`, default `example.com`),
  * a User account (`--user`, default `user`) in that domain with a password
    credential, so `user@example.com` can authenticate over JMAP,
  * optionally a SECOND User account (`--second-user` + `--second-user-pass`)
    in the same domain, so the live suite can prove cross-account permission
    isolation (one account must never read or destroy the other's data),
  * the `SystemSettings` default domain/hostname.

The password credential secret is an Argon2id PHC string, which is what
Stalwart stores and verifies (see the Stalwart v1.1.0 `PasswordCredential`
schema). It is generated here so the workflow never hard-codes a hash.

Only the Python standard library plus `argon2-cffi` is required.
"""

import argparse
import base64
import json
import sys
import urllib.error
import urllib.request

# The management API is the only untrusted-response surface in this script: a
# hostile or broken server must not be able to make it buffer an unbounded
# body. The bound is applied BEFORE decode, and the error preview is a small
# fixed slice of it.
MAX_MANAGEMENT_BODY_BYTES = 4 * 1024 * 1024
ERROR_PREVIEW_CHARS = 1024


def read_bounded(stream, limit=MAX_MANAGEMENT_BODY_BYTES):
    """Read at most `limit` bytes; one byte more is a typed refusal."""
    data = stream.read(limit + 1)
    if len(data) > limit:
        raise SystemExit(f"management response body exceeded {limit} bytes")
    return data


def jmap_call(base, user, password, calls, using=("urn:ietf:params:jmap:core", "urn:stalwart:jmap")):
    body = json.dumps({"using": list(using), "methodCalls": calls}).encode()
    token = base64.b64encode(f"{user}:{password}".encode()).decode()
    request = urllib.request.Request(
        base.rstrip("/") + "/",
        data=body,
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Basic {token}",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            payload = json.loads(read_bounded(response))
    except urllib.error.HTTPError as error:  # noqa: PERF203 - surface the body
        detail = read_bounded(error).decode(errors="replace")[:ERROR_PREVIEW_CHARS]
        raise SystemExit(f"JMAP call failed: HTTP {error.code}: {detail}") from error
    for name, result, _call_id in payload.get("methodResponses", []):
        # RFC 8620 §3.6.2: a method-level failure is `["error", {...}, id]`, so
        # it does NOT end with "/error" and must be rejected explicitly.
        if name == "error" or name.endswith("/error"):
            raise SystemExit(f"{name} failed: {json.dumps(result)}")
    return payload


def require_updated(payload, method, object_id):
    """Fail unless `method` acknowledged an update of `object_id`.

    A `notUpdated` entry (or a missing `updated` array) means the change was
    rejected while the HTTP request still succeeded; reporting `provisioned`
    then would leave the live suite pointing at a half-configured server.
    """
    for name, result, _call_id in payload.get("methodResponses", []):
        if name != method:
            continue
        if object_id not in (result.get("updated") or {}):
            raise SystemExit(
                f"{method} did not update {object_id!r}: {json.dumps(result)}"
            )
        return
    raise SystemExit(f"{method} missing from the response: {json.dumps(payload)}")


def first_created_id(payload, method):
    for name, result, _call_id in payload.get("methodResponses", []):
        if name == method:
            created = result.get("created") or {}
            for value in created.values():
                return value.get("id")
    raise SystemExit(f"{method} returned no created id: {json.dumps(payload)}")


def create_account(base, admin, admin_pass, domain_id, user, secret):
    """Create one User account with a password credential; return its id."""
    account = jmap_call(
        base,
        admin,
        admin_pass,
        [
            [
                "x:Account/set",
                {
                    "create": {
                        "usr": {
                            "@type": "User",
                            "name": user,
                            "domainId": domain_id,
                            "credentials": {"0": {"@type": "Password", "secret": secret}},
                        }
                    }
                },
                "c2",
            ]
        ],
    )
    return first_created_id(account, "x:Account/set")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default="http://127.0.0.1:8080/jmap")
    parser.add_argument("--admin", default="admin")
    parser.add_argument("--admin-pass", required=True)
    parser.add_argument("--domain", default="example.com")
    parser.add_argument("--hostname", default="mail.example.com")
    parser.add_argument("--user", default="user")
    parser.add_argument("--user-pass", required=True)
    # Optional second account: the live suite proves cross-account permission
    # isolation with it (one account must never read or destroy the other's
    # data). Both flags are needed together.
    parser.add_argument("--second-user", default="")
    parser.add_argument("--second-user-pass", default="")
    args = parser.parse_args()
    if bool(args.second_user) != bool(args.second_user_pass):
        parser.error("--second-user and --second-user-pass must be given together")

    # Imported here (not at module import) so the bounded-reader helpers above
    # can be unit-tested with the standard library alone.
    from argon2 import PasswordHasher

    hasher = PasswordHasher(time_cost=2, memory_cost=19456, parallelism=1)
    secret = hasher.hash(args.user_pass)

    domain = jmap_call(
        args.base,
        args.admin,
        args.admin_pass,
        [
            [
                "x:Domain/set",
                {"create": {"dom": {"name": args.domain}}},
                "c1",
            ]
        ],
    )
    domain_id = first_created_id(domain, "x:Domain/set")

    account_id = create_account(
        args.base, args.admin, args.admin_pass, domain_id, args.user, secret
    )

    second_id = None
    if args.second_user:
        second_secret = hasher.hash(args.second_user_pass)
        second_id = create_account(
            args.base,
            args.admin,
            args.admin_pass,
            domain_id,
            args.second_user,
            second_secret,
        )

    settings = jmap_call(
        args.base,
        args.admin,
        args.admin_pass,
        [
            [
                "x:SystemSettings/set",
                {
                    "update": {
                        "singleton": {
                            "defaultHostname": args.hostname,
                            "defaultDomainId": domain_id,
                        }
                    }
                },
                "c3",
            ]
        ],
    )
    require_updated(settings, "x:SystemSettings/set", "singleton")

    print(f"provisioned {args.user}@{args.domain} (domain={domain_id}, account={account_id})")
    if second_id is not None:
        print(
            f"provisioned {args.second_user}@{args.domain} "
            f"(domain={domain_id}, account={second_id})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
