"""Run against `cargo run -p tricore-rpc -- --mock`; Python standard library only."""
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


# Selecting mock explicitly prevents this demonstration from attaching hardware.
print(rpc("session.discover"))
print(rpc("session.attach", device="mock"))
try:
    rpc("memory.write", core=0, address="0xD0000000", data=[1, 2, 3, 4])
    print(rpc("memory.read", core=0, address="0xD0000000", length=4))
    rpc("registers.write", core=0, group=0, name="PC", value=4096)
    rpc("core.step", core=0)
    print(rpc("registers.read", core=0, group=0, name="PC"))
    breakpoint = rpc("breakpoints.add", core=0, address="0x1004",
                     size=1, kind="instruction")
    try:
        # Hardware scripts can poll these methods to watch breakpoint hits.
        # The mock stores breakpoints but does not simulate hitting them.
        print(rpc("core.state", core=0))
        print(rpc("registers.read", core=0, group=0, name="PC"))
    finally:
        rpc("breakpoints.remove", id=breakpoint["id"])
    print(rpc("session.exclusive", halt_cores=[0], operations=[
        {"method": "registers.read", "params": {"core": 0, "group": 0, "name": "PC"}},
        {"method": "memory.read", "params": {"core": 0, "address": "0xD0000000", "length": 4}},
    ]))
finally:
    print(rpc("session.detach"))
