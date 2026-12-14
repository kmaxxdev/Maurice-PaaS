import { For, Show, createSignal } from "solid-js";
import { create } from "@bufbuild/protobuf";
import { DependencyCondition, DependencySchema, HardeningSchema, VolumeSchema } from "../gen/maurice/v1/services_pb";
import type { Dependency, Hardening, Service, Volume } from "../gen/maurice/v1/services_pb";
import { ServiceKind } from "../gen/maurice/v1/common_pb";

const conditionName: Record<number, string> = {
  [DependencyCondition.STARTED]: "started",
  [DependencyCondition.HEALTHY]: "healthy",
  [DependencyCondition.COMPLETED]: "completed",
};

export function kindLabel(kind: ServiceKind): string {
  return kind === ServiceKind.STATEFUL ? "stateful" : kind === ServiceKind.JOB ? "job" : "stateless";
}

export function dependencyLine(d: Dependency): string {
  return `${d.service}:${conditionName[d.condition] ?? "started"}`;
}

export function volumeLine(v: Volume): string {
  return `${v.name}:${v.target}${v.readOnly ? ":ro" : ""}`;
}

const lines = (v: string) => v.split("\n").map((l) => l.trim()).filter(Boolean);
const list = (v: string) => v.split(/[\s,]+/).map((l) => l.trim()).filter(Boolean);

/**
 * Form state for dependencies, volumes and hardening. `depends_on` lines are
 * `name` or `name:started|healthy|completed`; volumes `name:/path` or `name:/path:ro`.
 */
export function createExtras(init?: Service) {
  const h = init?.hardening;
  const s = {
    deps: createSignal((init?.dependsOn ?? []).map(dependencyLine).join("\n")),
    volumes: createSignal((init?.volumes ?? []).map(volumeLine).join("\n")),
    readOnly: createSignal(h?.readOnly ?? false),
    noNewPrivileges: createSignal(h?.noNewPrivileges ?? false),
    init: createSignal(h?.init ?? false),
    tmpfs: createSignal((h?.tmpfs ?? []).join("\n")),
    capDrop: createSignal((h?.capDrop ?? []).join(", ")),
    capAdd: createSignal((h?.capAdd ?? []).join(", ")),
    shmSize: createSignal(h?.shmSize ?? ""),
    stopGrace: createSignal(h?.stopGracePeriod ?? ""),
    user: createSignal(h?.user ?? ""),
  };
  function build(): { dependsOn: Dependency[]; volumes: Volume[]; hardening: Hardening } {
    const dependsOn = lines(s.deps[0]()).map((l) => {
      const [service, cond = "started"] = l.split(":");
      const condition = { started: DependencyCondition.STARTED, healthy: DependencyCondition.HEALTHY, completed: DependencyCondition.COMPLETED }[cond];
      if (!service || condition === undefined) throw new Error(`bad dependency line: ${l} (name or name:started|healthy|completed)`);
      return create(DependencySchema, { service, condition });
    });
    const volumes = lines(s.volumes[0]()).map((l) => {
      const m = /^([^:/]+):(\/[^:]*)(?::(ro|rw))?$/.exec(l);
      if (!m) throw new Error(`bad volume line: ${l} (name:/path or name:/path:ro; host paths are not allowed)`);
      return create(VolumeSchema, { name: m[1], target: m[2], readOnly: m[3] === "ro" });
    });
    const hardening = create(HardeningSchema, {
      readOnly: s.readOnly[0](),
      noNewPrivileges: s.noNewPrivileges[0](),
      init: s.init[0](),
      tmpfs: lines(s.tmpfs[0]()),
      capDrop: list(s.capDrop[0]()),
      capAdd: list(s.capAdd[0]()),
      shmSize: s.shmSize[0]().trim(),
      stopGracePeriod: s.stopGrace[0]().trim(),
      user: s.user[0]().trim(),
    });
    return { dependsOn, volumes, hardening };
  }
  return { s, build };
}

type Extras = ReturnType<typeof createExtras>;

export function ExtrasFields(props: { x: Extras }) {
  const s = props.x.s;
  const text = (sig: typeof s.deps, id: string) => (
    <textarea id={id} class="mono" style={{ "min-height": "60px" }} value={sig[0]()} onInput={(e) => sig[1](e.currentTarget.value)} />
  );
  const input = (sig: typeof s.shmSize, id: string, placeholder: string, width = "110px") => (
    <input id={id} value={sig[0]()} onInput={(e) => sig[1](e.currentTarget.value)} placeholder={placeholder} style={{ width }} />
  );
  const check = (sig: typeof s.readOnly, id: string, label: string) => (
    <label style={{ "flex-direction": "row", "align-items": "center", gap: "6px" }}>
      <input id={id} type="checkbox" checked={sig[0]()} onChange={(e) => sig[1](e.currentTarget.checked)} />
      {label}
    </label>
  );
  return (
    <>
      <div class="grid" style={{ "grid-template-columns": "repeat(auto-fit, minmax(260px, 1fr))" }}>
        <label>
          <span>Depends on, one per line: <code>postgres:healthy</code>, <code>migrate:completed</code> (a job), <code>cache</code> = started. Starts after them; a redeploy of a dependency does not restart this service.</span>
          {text(s.deps, "sf-depends-on")}
        </label>
        <label>
          <span>Volumes, one per line: <code>name:/path</code> or <code>name:/path:ro</code>. Named volumes only. A stateful service without any keeps <code>data</code>; a volume removed here keeps its data.</span>
          {text(s.volumes, "sf-volumes")}
        </label>
      </div>
      <details>
        <summary class="small">Hardening</summary>
        <div class="row" style={{ "margin-top": "8px" }}>
          {check(s.readOnly, "sf-read-only", "read-only root filesystem")}
          {check(s.noNewPrivileges, "sf-no-new-privileges", "no new privileges")}
          {check(s.init, "sf-init", "init process")}
        </div>
        <div class="row">
          <label>Drop capabilities {input(s.capDrop, "sf-cap-drop", "all")}</label>
          <label>Add capabilities {input(s.capAdd, "sf-cap-add", "NET_BIND_SERVICE", "200px")}</label>
          <label>/dev/shm size {input(s.shmSize, "sf-shm-size", "64m", "80px")}</label>
          <label>Stop grace period {input(s.stopGrace, "sf-stop-grace", "30s", "80px")}</label>
          <label>User {input(s.user, "sf-user", "1000:1000")}</label>
        </div>
        <label>
          <span>Tmpfs mounts, one per line: <code>/tmp</code> or <code>/cache:size=64m,mode=1777</code></span>
          {text(s.tmpfs, "sf-tmpfs")}
        </label>
      </details>
    </>
  );
}

/** Dependencies and volumes of a service, for its page. */
export function DepsAndVolumes(props: { service: Service }) {
  const h = () => props.service.hardening;
  const hardeningItems = () => {
    const x = h();
    if (!x) return [];
    return [
      x.readOnly && "read-only root",
      x.noNewPrivileges && "no new privileges",
      x.init && "init",
      x.capDrop.length && `drop ${x.capDrop.join(", ")}`,
      x.capAdd.length && `add ${x.capAdd.join(", ")}`,
      x.tmpfs.length && `tmpfs ${x.tmpfs.join(", ")}`,
      x.shmSize && `shm ${x.shmSize}`,
      x.stopGracePeriod && `stop grace ${x.stopGracePeriod}`,
      x.user && `user ${x.user}`,
    ].filter(Boolean) as string[];
  };
  return (
    <>
      <div class="card">
        <h3>Depends on</h3>
        <Show when={props.service.dependsOn.length} fallback={<p class="muted small">No dependencies.</p>}>
          <table>
            <tbody>
              <For each={props.service.dependsOn}>
                {(d) => (
                  <tr>
                    <th class="mono">{d.service}</th>
                    <td><span class="pill">{conditionName[d.condition] ?? "started"}</span></td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </Show>
      </div>
      <div class="card">
        <h3>Volumes</h3>
        <Show when={props.service.volumes.length} fallback={<p class="muted small">No volumes.</p>}>
          <table>
            <thead><tr><th>Name</th><th>Mounted at</th><th /></tr></thead>
            <tbody>
              <For each={props.service.volumes}>
                {(v) => (
                  <tr>
                    <td class="mono">{v.name}</td>
                    <td class="mono">{v.target}</td>
                    <td>{v.readOnly ? <span class="pill">read-only</span> : ""}</td>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </Show>
        <Show when={hardeningItems().length}>
          <p class="muted small">Hardening: {hardeningItems().join(" · ")}</p>
        </Show>
      </div>
    </>
  );
}
