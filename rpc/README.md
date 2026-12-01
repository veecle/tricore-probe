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
must match the executable's architecture. The server does not start DAS or automatically launch Wine/Docker.
Explicit `flash.program` requests invoke a separately installed AURIXFlasher.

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
| `payload.call` | See SRAM payload section below | Results and restoration status; synchronous exclusive operation |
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
| `breakpoints.arm` | Same as `breakpoints.add`; core must be running | Halts, installs/activates, resumes inside one worker command; returns `id`, `resume_accepted`, `timings_ms` |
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
Breakpoints request hardware resources; `size` is the number of byte addresses
(use 1 for a single instruction address). The backend translates this to MCD's
inclusive range offset (`size - 1`). IDs become invalid on detach or session loss.
Follow the bundled Infineon demo's setup sequence: halt the core, add the
breakpoint, then resume. `breakpoints.add` activates the trigger set but does not
resume execution. A stop during setup is not evidence that the breakpoint fired.

`breakpoints.arm` performs that setup sequence without HTTP round trips while
halted. It does not wait for a hit; poll `core.state` and check PC afterward.
An immediate hit after resume is allowed. Timings are cumulative milliseconds
from worker-operation start, not exact halted duration. On failure, `error.data`
reports the phase, any known `breakpoint_id`, and whether creation was attempted.
It never retries resume or automatically removes a partially created trigger.
Remove the reported ID, or detach if creation failed before an ID was returned.
No hardware recovery or successful continuation is implied by a failed arm.

On hardware, `core.state` also returns `stop_reason`, `info`, `hardware_thread_id`,
`mcd_trigger_id`, and the MCD event flags in `events`. These are driver-reported
details, not an inferred stop cause. `mcd_trigger_id` is the native driver ID,
not the session-local ID returned by `breakpoints.add`. A `debug` state alone
does not establish that a particular breakpoint fired. The mock returns only
`state` and does not simulate hardware stop causes.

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
64 calls. HTTP bodies are limited to 17 MiB; the supervisor queue holds 64 commands.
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
all `D0..D15`, `A0..A15`, and payload context registers in group 0. Step adds two to PC; breakpoints do not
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


## Programming from hex bytes

`flash.program` converts contiguous hex bytes into an addressed Intel HEX file
and invokes the separately installed Infineon AURIXFlasher. No ELF or `objcopy`
is required. Start DAS and configure the executable **before starting the RPC
server**:

```powershell
$env:AURIX_FLASHER_PATH = 'C:\Infineon\AURIXFlasherSoftwareTool\AURIXFlasher.exe'
.\tricore-rpc.exe
```

That path is also the default. A request cannot choose an executable or supply
arbitrary command-line arguments. Native hardware programming is intended for
Windows; `--mock` never invokes the flasher or touches hardware.

```json
{"jsonrpc":"2.0","id":1,"method":"flash.program","params":{
  "das_id":0,
  "address":"0xA0100000",
  "data":"00000000",
  "erase":"affected_sectors",
  "start":false
}}
```

This is four zero bytes at the example address, **not a complete firmware image**.
Choose an address and image valid for your specific device. `data` (also accepted
as `input`) must contain 1..8 MiB of hex byte pairs without whitespace or a `0x`
prefix. Addresses must fit within 32 bits, including the end of the image.
The server validates encoding and bounds; the vendor tool handles device-specific
memory layout, alignment, and programming restrictions. UCB programming is not
enabled by this API.

Required options:

- `das_id`: explicit DAS port number passed as `-id`. This is the flasher's
  target selector, not a CPU index or a guaranteed alias for the MCD adapter index.
  Confirm the port assignment in DAS; it is not inferred from an attached session.
- `erase`: `affected_sectors` uses the flasher's documented image-selected erase
  default. Erasure can affect bytes outside the supplied range within those
  sectors; the server does **not** back up or restore neighboring contents.
  `off` passes `-erase off` for memory already appropriately erased. Neither mode
  implements arbitrary byte patching or whole-device erase.
- `start`: `false` passes `-start off`; `true` passes `-start on`. The flasher
  normally resets and halts on connection. This interrupts normal ECU execution.

Verification is always requested with `-ver on`. The effective command is:

```text
AURIXFlasher.exe -hex <temporary-input.hex> -id <das_id> -ver on -start off -log <temporary-log.xml>
```

`erase: "off"` adds `-erase off`, and `start: true` changes `-start off` to
`-start on`. The optional `timeout_ms` is 1..600000 (default 120000).
These flags follow [Infineon's CLI documentation](https://community.infineon.com/t5/Knowledge-Base-Articles/AURIX-MCU-Capabilities-of-the-AURIX-Flasher-Software-Tool/ta-p/448038).

The response contains a random job `id`, `state: "running"`, byte count, and
selected options. Poll it using:

```json
{"jsonrpc":"2.0","id":2,"method":"flash.status","params":{"id":"<job-id>"}}
```

Status is `running`, `succeeded`, or `failed`. Completion includes the exit code,
message, and the last 16 KiB each of stdout, stderr, and the vendor XML log.
`succeeded` means the flasher exited successfully with verification requested;
`outcome: "flasher_reported_success"` is not an independent readback check.
In mock mode the result is explicitly marked `mock: true`, `outcome: "simulated"`;
no flash contents are modeled or retained in the mock target.

The supervisor releases the current MCD session before launching the flasher.
A detach failure prevents launch. While programming, all target operations and
additional programming requests fail with `-32005`; `flash.status` and
`session.status` remain available. Afterward, explicitly call `session.attach`
to debug again. No old execution state or breakpoints are automatically restored.

A failed or timed-out job may have partially erased/programmed the target.
Timeout or excessive logs (4 MiB per output file) cause termination of the flasher
process; the job reports an unknown outcome. Nothing is automatically retried or
rolled back. Do not resend programming blindly after a lost HTTP response.
Normal server shutdown also terminates an active flasher. Only the latest 32
completed job results are retained, in memory, until server exit; temporary images
and log files are removed on normal cleanup. Flasher setup/launch and unknown-job
errors use `-32006`.

This integration is tested with generated HEX records, mock HTTP sessions, and
fake subprocesses. Physical flash programming with the vendor executable still
requires bench validation.


## Calling a function in SRAM

`payload.call` performs one serialized, synchronous debugger-assisted function
call on a selected attached core. It uploads code and a generated trampoline,
uses a private stack/CSA pool, and captures results before restoring the saved
register context. It does not reset the ECU or require a firmware mailbox.
This is an experimental TC1.6/TC1.6.2 bench feature; hardware validation remains
outstanding. TC1.8/TC4xx and arbitrary executable RAM mappings are not supported.

```json
{"jsonrpc":"2.0","id":1,"method":"payload.call","params":{
  "core":0,
  "address":"0x70100000",
  "input":"0090",
  "entry_offset":0,
  "scratch":{"address":"0x70004000","length":4096},
  "arguments":{"D4":123,"D5":456},
  "result_registers":["D2"],
  "timeout_ms":100,
  "resume_after":true
}}
```

`0090` is a minimal little-endian TriCore `RET` instruction, useful to exercise
call/return; it does not calculate a result. Replace it with a compiled function
linked for `address` (or position-independent code). No ELF relocation, runtime
startup, initialized globals, or Rust/C runtime is supplied. Use the normal
CALL/RET convention, not FCALL/FRET. The function must not enable interrupts,
change the memory map/protection/debug configuration, or depend on OS services.
Privilege and protection settings are inherited from the halted context.

Reserve both memory areas in the firmware/linker layout before use. The server
checks conservative address windows, not ownership or the exact chip's RAM sizes:

| Core | Code window (global PSPR, end exclusive) | Scratch window (global DSPR, end exclusive) |
|---|---|---|
| 0 | `0x70100000..0x70104000` | `0x70000000..0x70010000` |
| 1 | `0x60100000..0x60104000` | `0x60000000..0x60010000` |
| 2 | `0x50100000..0x50104000` | `0x50000000..0x50010000` |

Only cores 0..2 are initially accepted, and the core must exist and be selected
in the session. The code address is 4-byte aligned, and the hex input contains
whole 16-bit instructions. `entry_offset` is an even byte offset within that
input. The payload, padding, 10-byte trampoline, and a 256-byte-aligned 256-byte
trap table must all fit in the code window. Allow up to 524 extra bytes after
input for alignment, trampoline, and trap table. Flash, LMU, and local aliases
are rejected as upload addresses. Using PSPR avoids instruction-cache aliases;
the trampoline starts with ISYNC, which does not itself invalidate I-cache.

Scratch is 64-byte aligned, 4096..65536 bytes, and must fit wholly in the selected
DSPR window. Its first 1024 bytes hold 16 private 64-byte CSAs, followed by a
64-byte stack guard. The remaining space is a downward-growing stack, initially
pointed to by A10 at the region's upper end. Code/scratch contents are overwritten
and not restored. Simple checks reject overlap with the original PC, stack
pointer, and current CSA pointers, but cannot establish ownership of every live
allocation or linked context. Other cores/DMA must not use these reserved areas.

Arguments accept D4..D7 and A4..A7, matching the basic register argument interface.
No stack arguments or arbitrary register overrides are supported. A15 is reserved
for the payload entry. Results may select 1..16 data/address registers; D2 is the
usual integer return register. Upper-context registers are restored by RET, so
select result registers according to your function's actual ABI.

The operation:

1. Resolves required MCD registers across register groups, halts the core, and
   snapshots D0..D15, A0..A15, PCXI, FCX, LCX, BTV, PSW, ICR, and PC.
2. Uploads and reads back code and scratch, installs a completion breakpoint,
   masks ICR.IE, switches to private stack/CSA/trap state, and disables call-depth
   counting for the temporary call.
3. Executes `ISYNC; CALLI A15`. The payload's RET returns to a hardware breakpoint
   on a `J +0` instruction. Private trap vectors also contain `J +0`, parking a
   trapped payload until it is halted after timeout rather than executing the
   application's trap handlers with a temporary context.
4. Confirms completion PC, balanced context/stack, interrupt configuration, and
   stack guard, then captures result registers.
5. Removes the completion breakpoint and restores/readbacks every saved register
   (only writable ICR fields are compared; pending interrupts can change).
   Resumes only if the core was originally running **and** `resume_after` is true.
   An originally halted core stays halted.

`timeout_ms` is 1..10000 and covers execution polling, not total setup/restoration
time. Configure `--worker-timeout-ms` to allow at least that deadline plus 10000 ms;
the default 30000 covers all accepted payload deadlines. The HTTP client must
allow sufficient time for the full call. A lost client response does not cancel
execution and must not cause an automatic retry.

On timeout, unexpected stop, or failed verification/restoration, the operation
attempts to halt and returns `-32007`. `error.data` includes the phase, saved
registers and their groups, stopped PC/trap class when available, halt confirmation,
and cleanup failures. It does not automatically restore an uncertain execution
context or resume the application. Preserve this error response for manual
recovery. A failed MCD call can prevent halting, reported as `halted: false`. A worker
crash or supervisor deadline instead produces the existing `-32004` session-loss
error; the register snapshot may then be unavailable and target state is unknown.

This restores the listed register context, not all system state. Watchdogs are
neither disabled nor serviced. Other cores, peripherals, external watchdogs,
and time continue according to the target's existing debug configuration. Payload
writes outside reserved space are not undone. Traps/NMIs remain possible despite
masking ordinary interrupts. Do not assume a host timeout prevents ECU reset.

In `--mock` mode the call lifecycle completes deterministically with `mock: true`;
it does not interpret the input instructions or compute their results. Unit tests
exercise restoration and injected failures, and HTTP tests exercise the API.
Instruction/CSA/interrupt definitions are based on Infineon's
[TC1.6 instruction manual](https://www.infineon.com/assets/row/public/documents/10/44/infineon-tc2xx-architecture-vol2-usermanual-en.pdf)
and [TC1.6.2 architecture manual](https://www.infineon.com/assets/row/public/documents/10/44/infineon-aurix-architecture-vol1-usermanual-en.pdf).

### Client-controlled debug sequences

A client can serialize several calls that require decisions between replies.
Generate a random 128-bit value, hex-encode it, and send it in the
`X-RPC-Owner` header with `session.claim`, every subsequent request, and
`session.release` (both methods take empty params). Claims cover the entire
server worker, including attachment changes. Other callers receive a busy
error. Release only drops the reservation. A disconnected client can release
with the same token, or the operator can restart the server. A claim has no
automatic timeout or target-state rollback.

| Method | Parameters | Result |
| --- | --- | --- |
| `core.resume_global` | `core` | Requests MCD global run from the selected core |
| `breakpoints.list_native` | `core` | Array of native trigger IDs for that core |
| `breakpoints.add_exact_ip` | `core`, `address`, `kind="instruction"`, `size=1` | Session handle and native trigger ID. Uses the resolved instruction address space and checks the driver's returned request before activation |
| `breakpoints.remove_model` | `id` (session handle) | Removes a verified singleton native trigger without activating the remaining set. Physical trigger state is target dependent |
