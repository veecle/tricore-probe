"""List targets on the local DAS server. Uses the Python standard library."""
import itertools
import json
import urllib.request

ids = itertools.count(1)


def rpc(method, **params):
    request_id = next(ids)
    request = urllib.request.Request(
        "http://127.0.0.1:3000/rpc",
        data=json.dumps({"jsonrpc": "2.0", "id": request_id,
                         "method": method, "params": params}).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        payload = json.load(response)
    assert payload["id"] == request_id
    if "error" in payload:
        raise RuntimeError(payload["error"])
    return payload["result"]


if __name__ == "__main__":
    print(json.dumps(rpc("session.discover"), indent=2))
