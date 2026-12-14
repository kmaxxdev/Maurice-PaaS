import { For, Show, createResource, createSignal, onCleanup } from "solid-js";
import type { Plan } from "../gen/maurice/v1/common_pb";
import { BackupStatus, VerifyStatus, PlanRestoreRequest_Mode, type Backup } from "../gen/maurice/v1/backups_pb";
import { backups, errorText } from "../api";

const statusText = (b: Backup) =>
  b.status === BackupStatus.RUNNING ? "running" : b.status === BackupStatus.SUCCEEDED ? "ok" : b.status === BackupStatus.FAILED ? "failed" : "-";

const verifyText = (b: Backup) =>
  b.verifyStatus === VerifyStatus.RUNNING ? "verifying" : b.verifyStatus === VerifyStatus.PASSED ? "passed" : b.verifyStatus === VerifyStatus.FAILED ? "failed" : "-";

const size = (n: bigint) => {
  const v = Number(n);
  if (v < 1024) return `${v} B`;
  if (v < 1048576) return `${(v / 1024).toFixed(1)} KiB`;
  if (v < 1073741824) return `${(v / 1048576).toFixed(1)} MiB`;
  return `${(v / 1073741824).toFixed(2)} GiB`;
};

const when = (b: Backup) => (b.startedAt ? new Date(Number(b.startedAt.seconds) * 1000).toLocaleString() : "-");

/** Backups of a stateful PostgreSQL service: list, last result, run now, verify, restore plans. */
export function Backups(props: { serviceId: string; onPlan: (p: Plan) => void }) {
  const [error, setError] = createSignal("");
  const [list, { refetch }] = createResource(
    () => props.serviceId,
    async (id) => (await backups.list({ serviceId: id, limit: 20 })).backups,
  );
  const [schedule] = createResource(
    () => props.serviceId,
    async (id) => {
      try {
        return await backups.getSchedule({ serviceId: id });
      } catch {
        return undefined;
      }
    },
  );
  // Poll while anything is running.
  const timer = setInterval(() => {
    if ((list() ?? []).some((b) => b.status === BackupStatus.RUNNING || b.verifyStatus === VerifyStatus.RUNNING)) refetch();
  }, 3000);
  onCleanup(() => clearInterval(timer));

  async function act(f: () => Promise<unknown>) {
    setError("");
    try {
      await f();
    } catch (e) {
      setError(errorText(e));
    } finally {
      refetch();
    }
  }

  const last = () => (list() ?? [])[0];

  return (
    <div class="card" style={{ "grid-column": "1 / -1" }}>
      <div class="row">
        <h3>Backups</h3>
        <span class="muted small">
          {schedule()?.enabled ? `schedule ${schedule()!.onCalendar}, keep ${schedule()!.keepLast}, target ${schedule()!.target}` : "no schedule"}
        </span>
        <span style={{ "margin-left": "auto" }} />
        <button id="backup-run" onClick={() => act(() => backups.run({ serviceId: props.serviceId }))}>Run now</button>
      </div>
      <Show when={error()}>
        <p class="error small">{error()}</p>
      </Show>
      <Show when={last()}>
        {(b) => (
          <p class="small">
            Last: <b>{statusText(b())}</b> {when(b())}, {size(b().sizeBytes)}, {b().tables.length} tables, verify {verifyText(b())}
            <Show when={b().error}>
              <span class="error"> {b().error}</span>
            </Show>
            <Show when={b().verifySummary}>
              <span class="muted"> {b().verifySummary}</span>
            </Show>
          </p>
        )}
      </Show>
      <Show when={(list() ?? []).length} fallback={<p class="muted small">No backups yet.</p>}>
        <table>
          <thead>
            <tr><th>Started</th><th>Trigger</th><th>Status</th><th>Size</th><th>Rows</th><th>Verify</th><th /></tr>
          </thead>
          <tbody>
            <For each={list()}>
              {(b) => (
                <tr>
                  <td class="small">{when(b)}</td>
                  <td class="small">{b.trigger}</td>
                  <td class="small" title={b.error}>{statusText(b)}</td>
                  <td class="small mono">{size(b.sizeBytes)}</td>
                  <td class="small mono">{b.tables.reduce((n, t) => n + Number(t.rows), 0)}</td>
                  <td class="small" title={b.verifySummary}>{verifyText(b)}</td>
                  <td class="small">
                    <Show when={b.status === BackupStatus.SUCCEEDED}>
                      <button onClick={() => act(() => backups.verify({ id: b.id }))} disabled={b.verifyStatus === VerifyStatus.RUNNING}>Verify</button>
                      <button onClick={() => act(async () => props.onPlan(await backups.planRestore({ backupId: b.id, mode: PlanRestoreRequest_Mode.SCRATCH })))}>Restore to copy…</button>
                    </Show>
                  </td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </Show>
    </div>
  );
}
