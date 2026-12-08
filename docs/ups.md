# UPS power management (network NUT client)

Naslos can watch an external Uninterruptible Power Supply and shut the node
down gracefully before the battery runs out. Decision **D2**: this is a
**network** NUT client only. The API connects to an existing `upsd` over TCP
3493 and drives the shutdown itself — there is no USB handling, no `nut` client
sidecar and no new privileged pod.

## What it does

1. Polls the NUT server every 15 s (`UPS_POLL_SECONDS` overrides) and reads
   `ups.status`, `battery.charge` and `battery.runtime` with a bounded
   `LIST VAR …` exchange.
2. Raises alerts through every enabled channel (ntfy, webhook, SMTP, syslog):
   - `ups_on_battery` — utility power lost (once per outage),
   - `ups_low_battery` — the UPS reports `LB`,
   - `ups_comms_lost` — the server stopped answering during an outage,
   - `ups_shutdown` — the configured policy fired and the node is powering off.
   Alerts use transition hysteresis: one alert per outage, re-armed only after
   utility power returns. An ordinary recovery (no shutdown was triggered) is a
   plain info notice; a cancelled shutdown uses `ups_power_restored` at warning
   severity so default settings deliver it. Alert delivery runs off the poll
   loop, so a slow endpoint never eats the graceful VM-stop window. New event
   ids are offered to upgraded installs once, on load, and a later opt-out
   sticks (see [notifications.md](notifications.md)).
3. A manual **Test connection** or the dashboard card never starts a shutdown:
   only the poll loop drives the policy machine.
4. When the **shutdown policy** is reached, runs a bounded sequence:
   1. gracefully stop every running VM through vmd (ACPI powerdown),
   2. after the graceful window, force-stop any VM that survived,
   3. scale every installed app workload to zero,
   4. flush host writes (`sync` through the agent),
   5. power the node off through the Talos API.
   It **never** runs `zpool export`: Talos owns the pool lifecycle across a
   power-off. If utility power returns before the node has powered off (a
   positive `OL` with no `OB`), the sequence is cancelled at any stage and
   exactly what it changed is restored: the VMs it stopped and the app
   workloads it scaled (to their recorded prior replica counts; a cancel during
   the VM stages does not touch app workloads at all). A failed Talos power-off
   is retried with backoff (10 s, 20 s, 40 s, then 60 s) and alerted
   (`ups_shutdown_failed`) while the cancel remains available.
   An admin can abort a live sequence at any time with the **Cancel shutdown**
   button on the dashboard card or the settings panel
   (`POST /api/system/ups/cancel`); disabling the client aborts it the same way,
   so no path leaves a frozen half-shutdown. The exact set of stopped VMs and
   scaled app workloads (with their prior replica counts) is persisted to
   `/var/lib/naslos/ups-shutdown.json` (`UPS_SHUTDOWN_RECORD` overrides), so a
   restart mid-outage can still restore precisely those workloads. After an
   explicit cancel or disable, the shutdown policy is **disarmed until the UPS
   reports line power (`OL`) again**, so a cancel is not undone one poll later
   while the battery is still below the threshold. A settings save that only
   changes the policy while the UPS is still on battery does **not** re-arm it:
   only a positive `OL` does. A **power return** abort is different: the `OL`
   that triggered it is itself the re-arm, so the trigger stays armed and a
   renewed outage still shuts the node down (`ups_power_restored` does not leave
   the policy disarmed). A cancel that only restores a persisted record
   from a previous process (for example after comms loss) disarms the policy the
   same way, and the record is deleted only after the restore actually
   succeeds, so a failed restore is retried. A partial restore rewrites the
   record to only the workloads that failed, so a restart never re-seeds the
   ones already restored. Every abort reason goes through one code path.

## Configuration

Everything is set on the **UPS** settings panel in the UI (or
`PUT /api/system/settings`); nothing is a Helm installer key (D1).

| Field | Meaning |
| --- | --- |
| `enabled` | Turn the poll loop on. |
| `host` / `port` | The `upsd` address; port defaults to 3493. |
| `upsName` | The UPS name as `upsd` reports it (`LIST UPS`). |
| `shutdownTrigger` | `batteryPercent` or `secondsOnBattery`. |
| `batteryPercent` | The floor for `batteryPercent` (1–99, default 20). |
| `onBatterySeconds` | Continuous on-battery time for `secondsOnBattery` (≥ 30, default 300). |
| `gracefulVmTimeoutSeconds` | Graceful VM-stop window before the force-stop (30–1800, default 120). |
| credentials | Write-only `username`/`password`, stored in the `naslos-ups-credentials` Secret. Read-only variables need no credentials. |

The **Test connection** button calls `POST /api/system/ups/test` with the
**unsaved form values**, so it works before saving and never reports a
previously saved host. The probe validates the form with the same rule as a save
and reports the live status, charge and runtime without changing anything.

Numeric inputs are validated client-side (a cleared field is an error, not a
silent default), and the status block refreshes after a save or a successful
probe.

## Network egress (required)

The API pod can only reach the UPS host when the chart value
`networkPolicy.upsCIDR` is set. It is **empty by default** (no egress), so a
saved target cannot connect until an operator opts in:

```yaml
networkPolicy:
  upsCIDR: "192.168.1.0/24"   # or the single host as a /32
```

The policy is scoped to the API pod and to TCP 3493.

> **Limitation — not an installer key.** `networkPolicy.upsCIDR` is operator
> chart config, not part of the installer contract (D1 keeps the installer
> override set at its eight keys). A web upgrade re-renders the chart from the
> operator's values, so the CIDR **resets to empty** unless it is present in
> the operator's profile/values overlay. Keep it there to retain UPS egress
> across upgrades. This is stated here and in
> [deployment.md](deployment.md).

## Drill (test without a real UPS)

Run a NUT `dummy-ups` driver on a lab host and point the setting at it:

```bash
# On a lab machine (not the production node):
upsdrvctl -u root start            # dummy-ups, from nut
upsd -u root                       # serves localhost:3493
```

Then set `host` to that lab machine, `upsName` to the dummy UPS, and use
**Test connection**. Change the dummy driver's state file to `ups.status: OB LB`
and a low `battery.charge` to watch the alerts and, with a throwaway node, the
shutdown sequence. **Never run this against the production node.**

## Credentials and target validation

UPS names and usernames are single space-free tokens; a password may contain
spaces but never a control character or line break. Values are rejected in the
settings API before they reach the NUT stream, and again at the client, so a
stray newline can never inject a protocol command. A malformed
`battery.charge` reads as unknown, never 0%.

## Implementation

- `rust/api/src/ups.rs` — the NUT parser, `UpsReading`, and the injectable
  `Machine` / `ShutdownSequence` state machine (unit-tested without a UPS).
- `rust/api/src/ups_runtime.rs` — the poll loop and the async actions
  (vmd stop/force-stop, app scale-down, agent `sync`, Talos power-off, cancel).
- `rust/api/src/server/system_settings.rs` — the settings, test and status
  routes and the credential Secret handling.
