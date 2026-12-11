#!/usr/bin/env python3
"""Rewrite the vendored Authelia subchart schema to resolve offline.

Provenance: `charts/naslos/charts/authelia-0.11.22.tgz` is the upstream
Authelia Helm chart (Apache-2.0, https://github.com/authelia/authelia), vendored
unmodified except for this one schema change. Upstream's
`values.schema.json` references Kubernetes definitions at
`https://charts.authelia.com/definitions.json`. Helm fetches that URL during
`helm lint`/`template`/`install`/`upgrade`, so every render depended on an
external, rate-limited (Cloudflare-fronted) endpoint and failed intermittently
with "external schema $ref resolution is not supported". That made the CI gate
and a fresh install flaky.

This script downloads the published definitions once, inlines them under
`definitions` in the chart's `values.schema.json`, rewrites the seven external
`$ref`s to local `#/definitions/...` pointers, and repacks the archive. The
result validates exactly the same values with no network access.

Usage (run once per Authelia chart bump, then commit the repacked tgz):

    python3 scripts/inline-authelia-schema.py \
        --chart charts/naslos/charts/authelia-0.11.22.tgz \
        --definitions-url https://charts.authelia.com/definitions.json

    # or, without network, from the committed snapshot the Makefile uses:
    python3 scripts/inline-authelia-schema.py \
        --chart charts/naslos/charts/authelia-0.11.22.tgz \
        --definitions-file scripts/data/authelia-0.11.22-definitions.json

Verify offline:

    HTTPS_PROXY=http://127.0.0.1:9 helm lint charts/naslos \
        -f charts/naslos/values.yaml -f charts/naslos/values-vm.yaml
"""

from __future__ import annotations

import argparse
import io
import json
import os
import tarfile
import tempfile
import urllib.request


def fetch(url: str) -> dict:
    req = urllib.request.Request(url, headers={"User-Agent": "naslos-schema-inline/1"})
    with urllib.request.urlopen(req, timeout=60) as response:
        return json.load(response)


def rewrite(node: object, prefix: str, definitions: dict, missing: list[str]) -> None:
    if isinstance(node, dict):
        for key, value in list(node.items()):
            if key == "$ref" and isinstance(value, str) and value.startswith(prefix):
                name = value[len(prefix) :]
                if name not in definitions:
                    missing.append(name)
                node[key] = f"#/definitions/{name}"
            else:
                rewrite(value, prefix, definitions, missing)
    elif isinstance(node, list):
        for value in node:
            rewrite(value, prefix, definitions, missing)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--chart", required=True)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--definitions-url")
    source.add_argument(
        "--definitions-file",
        help="a committed snapshot of the definitions JSON, used offline",
    )
    parser.add_argument("--out", default=None)
    args = parser.parse_args()

    if args.definitions_file:
        with open(args.definitions_file, encoding="utf-8") as handle:
            definitions = json.load(handle)["definitions"]
        # The archive's $refs all point at the canonical URL, so the prefix is
        # fixed regardless of where the snapshot came from.
        prefix = "https://charts.authelia.com/definitions.json#/definitions/"
    else:
        prefix = args.definitions_url + "#/definitions/"
        definitions = fetch(args.definitions_url)["definitions"]

    with tarfile.open(args.chart, "r:gz") as archive:
        members = archive.getmembers()
        root = members[0].name.split("/")[0]
        schema_name = f"{root}/values.schema.json"
        schema_member = archive.extractfile(schema_name)
        if schema_member is None:
            raise SystemExit(f"{schema_name} not found in {args.chart}")
        schema = json.load(schema_member)
        payloads = {m.name: archive.extractfile(m).read() for m in members if m.isfile()}

    missing: list[str] = []
    rewrite(schema, prefix, definitions, missing)
    if missing:
        raise SystemExit(f"definitions missing upstream: {sorted(set(missing))}")
    schema.setdefault("definitions", {}).update(definitions)
    payloads[schema_name] = json.dumps(schema, indent=2, sort_keys=True).encode()

    out = args.out or args.chart
    # Create the temp file beside the destination: `os.replace` is atomic only
    # within a filesystem, and /tmp is often a different device from the repo
    # (EXDEV otherwise).
    fd, tmp = tempfile.mkstemp(suffix=".tgz", dir=os.path.dirname(os.path.abspath(out)))
    os.close(fd)
    with tarfile.open(tmp, "w:gz") as archive:
        for member in members:
            info = tarfile.TarInfo(member.name)
            info.mode = member.mode
            info.mtime = member.mtime
            info.type = member.type
            if member.isfile():
                data = payloads[member.name]
                info.size = len(data)
                archive.addfile(info, io.BytesIO(data))
            elif member.isdir():
                archive.addfile(info)
    os.replace(tmp, out)
    print(f"rewrote {schema_name} with {len(definitions)} inlined definitions -> {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
