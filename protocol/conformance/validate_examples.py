"""Validates every example of protocol/examples/manifest.json against its JSON Schema.

Usage: python3 -I protocol/conformance/validate_examples.py protocol
Needs the `jsonschema` package (4.18+, with `referencing`).
"""
import json
import pathlib
import sys

from jsonschema import Draft202012Validator
from referencing import Registry, Resource

SCHEMA_BY_DIRECTION = {
    ("v0", "client"): "v0/client.json",
    ("v0", "server"): "v0/server.json",
    ("v1", "client"): "v1/client.json",
    ("v1", "server"): "v1/server.json",
    ("v0", "signaling-request"): "v0/signaling-request.json",
    ("v0", "signaling-event"): "v0/signaling-event.json",
    ("v0", "relay-event"): "v0/relay-event.json",
    ("v0", "relay-udp"): "v0/relay-udp.json",
    ("v1", "peer"): "v1/peer.json",
}


def main(root):
    root = pathlib.Path(root)
    schemas = {}
    registry = Registry()
    for path in sorted((root / "schema").rglob("*.json")):
        schema = json.loads(path.read_text())
        schemas[path.relative_to(root / "schema").as_posix()] = schema
        registry = registry.with_resource(schema["$id"], Resource.from_contents(schema))
    for schema in schemas.values():
        Draft202012Validator.check_schema(schema)

    manifest = json.loads((root / "examples" / "manifest.json").read_text())
    listed = {entry["file"] for entry in manifest["examples"]}
    on_disk = {p.relative_to(root / "examples").as_posix() for p in (root / "examples").rglob("*.json")} - {"manifest.json"}
    failures = [f"not in manifest: {f}" for f in sorted(on_disk - listed)]
    failures += [f"missing file: {f}" for f in sorted(listed - on_disk)]

    for entry in manifest["examples"]:
        schema_file = SCHEMA_BY_DIRECTION[(entry["version"], entry["direction"])]
        validator = Draft202012Validator(schemas[schema_file], registry=registry)
        instance = json.loads((root / "examples" / entry["file"]).read_text())
        errors = sorted(validator.iter_errors(instance), key=lambda e: e.path)
        if errors:
            failures.append(f"{entry['file']} vs {schema_file}: {errors[0].message[:300]}")

    for failure in failures:
        print("FAIL", failure)
    print(f"{len(manifest['examples'])} examples, {len(schemas)} schemas, {len(failures)} failures")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "protocol"))
