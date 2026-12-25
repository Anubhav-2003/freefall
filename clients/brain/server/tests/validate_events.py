"""Every brain event recorded by tests/session.rs validates against the protocol.

    FREEFALL_RECORD=/tmp/events.jsonl cargo test -p freefall-server --test session
    python clients/brain/server/tests/validate_events.py /tmp/events.jsonl
"""

import json
import sys
from pathlib import Path

from jsonschema import Draft202012Validator

spec = json.loads((Path(__file__).parents[4] / "protocol" / "freefall-protocol.v1.json").read_text())
data_of = {}
for name, schema in spec["$defs"].items():
    for event in schema.get("x-events", []):
        if schema.get("x-direction") != "client-to-brain":
            data_of.setdefault(event, []).append(name)


def check(value, name):
    Draft202012Validator({"$ref": f"#/$defs/{name}", "$defs": spec["$defs"]}).validate(value)


seen = {}
for line in Path(sys.argv[1]).read_text().splitlines():
    event = json.loads(line)
    check(event, "Envelope")
    assert {"id", "session", "ts"} <= set(event), event
    names = data_of[event["type"]]
    errors = []
    for name in names:
        try:
            check(event["data"], name)
            break
        except Exception as exc:
            errors.append(f"{name}: {getattr(exc, 'message', exc)}")
    else:
        raise SystemExit(f"{event['type']} does not validate: {errors}\n{line}")
    seen[event["type"]] = seen.get(event["type"], 0) + 1
assert seen, "nothing recorded"
print(sum(seen.values()), "events valid:", dict(sorted(seen.items())))
