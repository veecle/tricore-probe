# Persistent local debug RPC

`tricore-rpc` keeps an MCD debug session open across HTTP requests. The HTTP
process supervises a persistent child process that owns every vendor DLL call
and target handle. The child stays attached during normal use. A native crash
or stalled DLL cannot take down the HTTP process.

## Download a Windows executable

Open this repository's **Actions → Build RPC for Windows x64**, select a
successful run, then download **tricore-rpc-windows-x64** from its Artifacts
section (or the download link in the run summary). Extract the ZIP and read
`START-HERE.txt`. GitHub sign-in is required to download Actions artifacts.

```powershell
.\tricore-rpc.exe --mock --port 3000
```

No Rust installation is needed on the destination PC. Hardware mode still needs
64-bit Infineon DAS and the adapter drivers. The package includes the executable,
API documentation, Python example, licenses, dependency lockfile, build identity,
and executable SHA-256 checksum. It does not include vendor DLLs or drivers.

The workflow builds `x86_64-pc-windows-msvc` (Windows x64) in release mode, tests
the release executable with the mock backend, and links its C runtime statically.
The same executable launches the isolated MCD worker automatically.

Relevant pushes create a new download; artifacts are retained for 90 days,
subject to repository policy. Once the workflow is on the default branch, you
can also use **Run workflow** and choose a branch to build a fresh copy.

## Run

For hardware, run the Windows executable with Infineon DAS installed and its
server already running (for example, `tas_server_console.exe 0`).

```sh
cargo run -p tricore-rpc -- --port 3000
```

DLL selection, in order:

1. `--mcd-dll PATH`, if supplied (resolved before starting the server).
2. `TRICORE_MCD_DLL`, if supplied.
3. `DAS_HOME`, then DAS64/DAS directories under Windows Program Files roots.

For a 64-bit process, each installation is checked for `clients/mcdxdas.dll`
then `bin/mcdxdas.dll`. A 32-bit process checks `win32` then `bin`. An explicit
missing DLL fails rather than silently selecting another installation. The DLL
must match the executable's architecture. The server does not start DAS, flash
firmware, or automatically launch Wine/Docker.

```powershell
cargo run -p tricore-rpc -- --mcd-dll 'C:\Program Files\DAS64\clients\mcdxdas.dll'
```

For API development on macOS, Linux, or Windows without hardware:

```sh
cargo run -p tricore-rpc -- --mock --port 3000
python3 rpc/examples/session.py
```

HTTP binds only to `127.0.0.1`. Send `POST /rpc` with
`Content-Type: application/json`. Browser Origin headers and foreign Host
headers are rejected. Local processes share control without authentication;
do not expose this endpoint through a network proxy. Worker IPC uses a separate
loopback socket, a random startup token and length-delimited JSON. Vendor stdout
is discarded and cannot corrupt the IPC protocol; stderr remains diagnostic.

## Discover and attach

```sh
curl http://127.0.0.1:3000/rpc -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"session.discover"}'

curl http://127.0.0.1:3000/rpc -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"session.attach","params":{"adapter":0,"system":0,"target":0,"cores":[0]}}'
```

Discovery enumerates adapters, then systems, devices, and cores without opening
core handles. An adapter can have an empty target list or an enumeration error.
`target` selects the device index within the chosen system. Omitted system/device
indices are accepted only when exactly one choice exists. Omitted `cores` opens
all cores on that device; explicit selection opens only those cores. Core indices
in later requests remain device indices, not positions in the selected list.

The legacy `device` parameter is an adapter-description substring filter. Use
it instead of `adapter`, not together. Indices are enumeration-local; rediscover
after changing hardware. One server session owns one selected device. A second
attach or discovery request while attached fails until explicitly detached.

Neither attach nor an HTTP client disconnect requests halt, reset or resume.

## Methods

Parameters are named objects. Unknown fields are rejected. Indices are zero-based;
register names are case-sensitive. Parameters are required unless marked optional.

| Method | Parameters | Result |
| --- | --- | --- |
| `session.discover` | none; detached only | Adapters with system/device/core lists |
| `session.attach` | optional `adapter` or `device`; optional `system`, `target`, `cores` | Attached status |
| `session.status` | none | `attached`, `lost`, `generation`, backend; worker PID if alive |
| `session.detach` | none | `{"attached":false}` after cleanup |
| `session.exclusive` | `operations`; optional `halt_cores` | Results and restoration report |
| `core.state` | `core` | `{"state":"running"}` or halted/debug/unknown/custom |
| `core.halt`, `core.resume`, `core.step` | `core` | `{}`; step executes one instruction |
| `core.reset_classes` | `core` | Reset indices and descriptions |
| `core.reset` | `core`, `class`, `halt`: boolean | `{}` |
| `memory.spaces` | `core` | Space IDs, names, address ranges, address-unit sizes |
| `memory.read` | `core`, `address`, `length`; optional `space`, `width` | `{"data":[0,1,2,...]}` |
| `memory.write` | `core`, `address`, `data`; optional `space`, `width` | `{}` |
| `registers.read` | `core`, `group`, `name` | `{"value":123}` |
| `registers.write` | `core`, `group`, `name`, `value`: u32 | `{}` |
| `breakpoints.add` | `core`, `address`, `size`, `kind`: `instruction` or `read_write` | Session-local `{"id":1}` |
| `breakpoints.remove` | `id` | `{}` |

Addresses accept unsigned JSON integers or `"0xD0000000"` strings. Transfers are
1–65536 bytes and must fit in one byte-addressable memory space. Without `space`,
the matching descriptor must be unique. With overlapping spaces, inspect
`memory.spaces` and select explicitly. Descriptors are cached until reset or
reattach. `width` can be 1, 2 or 4 bytes and requires aligned address and length;
otherwise naturally aligned widths up to four bytes are chosen per chunk.
Use an explicit width for peripherals that require a particular access size.

Transfers are split at the driver's payload limit. Every chunk must report one
completed transaction and its full byte count. Partial or inconsistent transfers
fail without retrying or returning a partially filled read buffer as valid data.
`error.data` reports completed preceding bytes, the failed address, and any
reported partial byte count. Writes may already have taken effect. A successful
multi-chunk read is not an atomic or independently verified snapshot.

Register access preserves MCD address-space metadata and supports 32-bit registers.
`memory.write` performs raw RAM/MMIO writes, not flash programming.
Breakpoints request hardware resources; `size` is the MCD address range (use 1
for a single instruction address). IDs become invalid on detach or session loss.

## Exclusive operations

An ordinary JSON-RPC batch executes in array order but permits other clients to
interleave between calls. `session.exclusive` sends one compound worker command:

```json
{
  "jsonrpc": "2.0", "id": 3, "method": "session.exclusive",
  "params": {
    "halt_cores": [0],
    "operations": [
      {"method":"registers.read","params":{"core":0,"group":0,"name":"PC"}},
      {"method":"memory.read","params":{"core":0,"address":"0xD0000000","length":64}}
    ]
  }
}
```

Only memory-space queries, memory reads/writes, register reads/writes, and core
state queries are accepted inside the sequence. All operations are validated
before execution. Limit: 64 operations and 1 MiB total requested read output.
There is no nesting, lifecycle command, or run-control command inside the list.

The worker reads initial states of every `halt_cores` entry before changing any
core. It halts and confirms only initially running cores, then performs the list.
On success or ordinary operation failure it attempts to resume every core whose
halt was attempted, and confirms running state. Originally halted/debug cores
are not resumed. Confirmation polling is bounded to two seconds per transition.
The worker command deadline still applies to the entire sequence.

Results include `completed_operations`, `results`, `restoration`, and
`restoration_confirmed`. On failure they appear in `error.data`, alongside the
operation error. Earlier writes are not rolled back. Cleanup failures are
reported rather than hidden. A child crash/deadline cannot guarantee restoration:
inspect and recover target state after explicitly reattaching.

Exclusive means exclusive to this server's clients. It does not exclude another
debugger, DMA, HSM, or other target bus masters and does not create an atomic
whole-device snapshot. No HSM/ECC recovery algorithms are included.

## Failure handling and shutdown

JSON-RPC 2.0 IDs, notifications and batches are supported. Notifications return
HTTP 204 without a result; use IDs when success matters. Batches contain at most
64 calls. HTTP bodies are limited to 1 MiB; the supervisor queue holds 64 commands.
An accepted operation continues if its HTTP client disconnects.

`--worker-timeout-ms` sets the per-command deadline (default 30000). Startup has
a separate five-second deadline. If the worker crashes, disconnects or exceeds
its deadline, it is terminated/reaped and the session becomes lost. The interrupted
command returns `-32004` with an unknown outcome. No command is automatically
replayed. Subsequent target operations fail until an explicit `session.attach`
succeeds. Discovery is allowed after loss but does not recover the old session.
`generation` identifies worker incarnations; it is not a unique physical target ID.

Service errors:

- `-32000`: backend/compound operation failed; inspect partial effects and cleanup.
- `-32001`: wrong session state.
- `-32002`: queue full; request was not executed.
- `-32003`: startup, supervisor or shutdown failure; inspect the message.
- `-32004`: session lost, or final handle cleanup failed; inspect outcome details.

Standard JSON-RPC parse/request/method/parameter errors retain their standard codes.

Detach removes this session's breakpoints, closes its core/server handles and
exits MCD. It does not explicitly reset or resume the target. A breakpoint-removal
failure keeps the session attached for inspection/retry. A final handle-close
failure instead marks the session lost, because those handles must not be reused.
Driver disconnect behavior may affect the target independently.

Ctrl+C stops accepting work. An in-flight command may be interrupted by terminating
the child, leaving target state unknown. An idle worker gets up to two seconds for
normal cleanup before termination. Killing a vendor process does not restore a
halted target. HTTP remains independent of vendor failures, but abrupt termination
of the HTTP process itself is outside the orderly-shutdown guarantee.

The mock has one core, memory space 1, sparse zero-filled memory and registers
`PC`, `D0`, `D1`, `A0`, `PSW` in group 0. Step adds two to PC; breakpoints do not
simulate instruction execution. Reattach creates a fresh mock. Tests validate
service behavior and injected failures, not physical hardware.

## Validation

```sh
cargo test -p tricore-rpc
cargo test -p rust-mcd -- --skip mcd_bindings::
cargo clippy -p tricore-rpc -p rust-mcd --all-targets -- -D warnings
cargo fmt -p tricore-rpc -p rust-mcd --check
```

Tests launch local child processes. Process-exit recovery runs on Windows/macOS/Linux;
the suspended-process timeout test uses Unix signals. Windows-generated C runtime
layout tests are excluded by the portable library command above. CI also runs the
complete `rust-mcd` test suite on Windows.
