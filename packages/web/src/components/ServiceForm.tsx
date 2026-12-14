import { For, Show, createSignal } from "solid-js";
import { create } from "@bufbuild/protobuf";
import { ServiceSchema } from "../gen/maurice/v1/services_pb";
import type { Service } from "../gen/maurice/v1/services_pb";
import { ServiceKind } from "../gen/maurice/v1/common_pb";
import type { WorkspacePorts } from "../gen/maurice/v1/workspaces_pb";
import { ExtrasFields, createExtras } from "./ServiceExtras";

/**
 * A plain form for the common case. Ports are one per line as
 * `container` or `container:hostPort` or `container:hostIp:hostPort`; env as
 * `KEY=value`, `KEY={{service.field}}` or `KEY=secret:name`.
 */
export function ServiceForm(props: { initial?: Service; secretNames?: string[]; ports?: WorkspacePorts; onSubmit: (s: Service) => void; submitLabel?: string }) {
  const init = props.initial;
  const [name, setName] = createSignal(init?.name ?? "");
  type Kind = "stateless" | "stateful" | "job";
  const [kind, setKind] = createSignal<Kind>(init?.kind === ServiceKind.STATEFUL ? "stateful" : init?.kind === ServiceKind.JOB ? "job" : "stateless");
  const extras = createExtras(init);
  const [sourceKind, setSourceKind] = createSignal<"image" | "build">(init?.source.case === "dockerfilePath" ? "build" : "image");
  const [image, setImage] = createSignal(init?.source.case === "imageRef" ? init.source.value : "");
  const [dockerfile, setDockerfile] = createSignal(init?.source.case === "dockerfilePath" ? init.source.value : "Dockerfile");
  const [buildContext, setBuildContext] = createSignal(init?.buildContext ?? "");
  const [buildArgs, setBuildArgs] = createSignal(
    Object.entries(init?.buildArgs ?? {})
      .map(([k, v]) => `${k}=${v}`)
      .join("\n"),
  );
  const [buildInputs, setBuildInputs] = createSignal((init?.buildInputs ?? []).join("\n"));
  const [buildTarget, setBuildTarget] = createSignal(init?.buildTarget ?? "");
  const [ports, setPorts] = createSignal(
    (init?.ports ?? []).map((p) => (p.published ? `${p.containerPort}:${p.hostIp}:${p.hostPort}` : `${p.containerPort}`)).join("\n"),
  );
  const [env, setEnv] = createSignal(
    (init?.env ?? [])
      .map((e) => `${e.key}=${e.value.case === "secretName" ? `secret:${e.value.value}` : e.value.case === "template" ? `template:${e.value.value}` : e.value.case ? e.value.value : ""}`)
      .join("\n"),
  );
  const [cpu, setCpu] = createSignal(init?.cpu ? String(init.cpu) : "");
  const [memory, setMemory] = createSignal(init?.memory ? String(Number(init.memory) / 1048576) : "");
  const [healthCmd, setHealthCmd] = createSignal(init?.healthCmd ?? "");
  const [healthInterval, setHealthInterval] = createSignal(init?.healthInterval ?? "");
  const [healthTimeout, setHealthTimeout] = createSignal(init?.healthTimeout ?? "");
  const [healthRetries, setHealthRetries] = createSignal(init?.healthRetries ? String(init.healthRetries) : "");
  const [healthStartPeriod, setHealthStartPeriod] = createSignal(init?.healthStartPeriod ?? "");
  const [command, setCommand] = createSignal((init?.command ?? []).join("\n"));
  const [ulimits, setUlimits] = createSignal((init?.ulimits ?? []).join("\n"));
  const [error, setError] = createSignal("");

  function build(): Service {
    const portList = ports()
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean)
      .map((l) => {
        const parts = l.split(":");
        const containerPort = Number(parts[0]);
        if (!containerPort) throw new Error(`bad port line: ${l}`);
        if (parts.length === 1) return { containerPort, published: false, hostIp: "", hostPort: 0 };
        if (parts.length === 2) return { containerPort, published: true, hostIp: "127.0.0.1", hostPort: Number(parts[1]) };
        return { containerPort, published: true, hostIp: parts[1], hostPort: Number(parts[2]) };
      });
    const envList = env()
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean)
      .map((l) => {
        const i = l.indexOf("=");
        if (i <= 0) throw new Error(`bad env line: ${l}`);
        const key = l.slice(0, i);
        const v = l.slice(i + 1);
        if (v.startsWith("secret:")) return { key, value: { case: "secretName" as const, value: v.slice(7) } };
        if (v.startsWith("template:")) return { key, value: { case: "template" as const, value: v.slice(9) } };
        if (/^\{\{[^{}]+\}\}$/.test(v)) return { key, value: { case: "ref" as const, value: v } };
        if (v.startsWith("{{")) return { key, value: { case: "template" as const, value: v } };
        return { key, value: { case: "literal" as const, value: v } };
      });
    const argList: Record<string, string> = {};
    for (const l of buildArgs().split("\n").map((l) => l.trim()).filter(Boolean)) {
      const i = l.indexOf("=");
      if (i <= 0) throw new Error(`bad build arg line: ${l}`);
      argList[l.slice(0, i)] = l.slice(i + 1);
    }
    const retries = healthRetries().trim();
    if (retries && !/^[1-9][0-9]*$/.test(retries)) throw new Error(`health retries must be a positive number: ${retries}`);
    const lines = (v: string) => v.split("\n").map((l) => l.trim()).filter(Boolean);
    return create(ServiceSchema, {
      name: name().trim(),
      kind: kind() === "stateful" ? ServiceKind.STATEFUL : kind() === "job" ? ServiceKind.JOB : ServiceKind.STATELESS,
      ...extras.build(),
      source: sourceKind() === "image" ? { case: "imageRef", value: image().trim() } : { case: "dockerfilePath", value: dockerfile().trim() },
      buildContext: sourceKind() === "build" ? buildContext().trim() : "",
      buildArgs: sourceKind() === "build" ? argList : {},
      buildInputs: sourceKind() === "build" ? lines(buildInputs()) : [],
      buildTarget: sourceKind() === "build" ? buildTarget().trim() : "",
      ports: portList,
      env: envList,
      cpu: cpu() ? Number(cpu()) : 0,
      memory: memory() ? BigInt(Math.round(Number(memory()) * 1048576)) : 0n,
      healthCmd: healthCmd().trim(),
      healthInterval: healthInterval().trim(),
      healthTimeout: healthTimeout().trim(),
      healthRetries: retries ? Number(retries) : 0,
      healthStartPeriod: healthStartPeriod().trim(),
      // One argument per line, taken as written (no shell splitting); blank lines dropped.
      command: command().split("\n").filter((l) => l.trim() !== ""),
      ulimits: lines(ulimits()),
    });
  }

  return (
    <form
      style={{ display: "grid", gap: "10px" }}
      onSubmit={(e) => {
        e.preventDefault();
        setError("");
        try {
          props.onSubmit(build());
        } catch (err) {
          setError(err instanceof Error ? err.message : String(err));
        }
      }}
    >
      <div class="row">
        <label>
          Name
          <input id="sf-name" value={name()} onInput={(e) => setName(e.currentTarget.value)} required pattern="[a-z0-9]([a-z0-9-]*[a-z0-9])?" placeholder="web" disabled={!!init} />
        </label>
        <label>
          Kind
          <select id="sf-kind" value={kind()} onChange={(e) => setKind(e.currentTarget.value as Kind)}>
            <option value="stateless">stateless (blue-green later)</option>
            <option value="stateful">stateful (restart, data volume)</option>
            <option value="job">job (runs to completion on deploy)</option>
          </select>
        </label>
        <label>
          Source
          <select id="sf-source" value={sourceKind()} onChange={(e) => setSourceKind(e.currentTarget.value as "image" | "build")}>
            <option value="image">image</option>
            <option value="build">Dockerfile in the project repository</option>
          </select>
        </label>
        <Show when={sourceKind() === "image"} fallback={
          <>
            <label>
              Dockerfile path
              <input id="sf-dockerfile" value={dockerfile()} onInput={(e) => setDockerfile(e.currentTarget.value)} style={{ width: "220px" }} />
            </label>
            <label>
              Build context (empty = Dockerfile's directory)
              <input id="sf-context" value={buildContext()} onInput={(e) => setBuildContext(e.currentTarget.value)} placeholder="." style={{ width: "160px" }} />
            </label>
            <label>
              Target stage (empty = last)
              <input id="sf-build-target" value={buildTarget()} onInput={(e) => setBuildTarget(e.currentTarget.value)} style={{ width: "120px" }} />
            </label>
          </>
        }>
          <label>
            Image
            <input id="sf-image" value={image()} onInput={(e) => setImage(e.currentTarget.value)} placeholder="docker.io/library/postgres:16" style={{ width: "300px" }} required />
          </label>
        </Show>
      </div>
      <div class="grid" style={{ "grid-template-columns": "repeat(auto-fit, minmax(260px, 1fr))" }}>
        <label>
          <span>
            Ports, one per line: <code>5432</code> internal, <code>80:{props.ports?.nextFree || 18080}</code> published on loopback, <code>80:0.0.0.0:{props.ports?.nextFree || 8080}</code> public
            <Show when={props.ports}>{(p) => <> · host ports must be inside <code>{p().blockStart}–{p().blockStart + p().blockSize - 1}</code>{p().nextFree ? <>, next free <code>{p().nextFree}</code></> : ", block is full"}</>}</Show>
          </span>
          <textarea id="sf-ports" class="mono" style={{ "min-height": "80px" }} value={ports()} onInput={(e) => setPorts(e.currentTarget.value)} />
        </label>
        <label>
          <span>Environment, one per line: <code>KEY=value</code>, <code>KEY={"{{"}postgres.url{"}}"}</code> (also <code>.host .port .user .password .database .domain .public_url</code>; credentials stay secret), <code>KEY=secret:name</code>, <code>KEY=template:https://${"${"}API_HOST{"}"}/v1</code> (variables, secrets and references mixed with text)</span>
          <textarea id="sf-env" class="mono" style={{ "min-height": "80px" }} value={env()} onInput={(e) => setEnv(e.currentTarget.value)} />
        </label>
      </div>
      <Show when={sourceKind() === "build"}>
        <label>
          <span>Build arguments, one per line: <code>KEY=value</code> (inlined at build time, e.g. public URLs for a front-end)</span>
          <textarea id="sf-build-args" class="mono" style={{ "min-height": "60px" }} value={buildArgs()} onInput={(e) => setBuildArgs(e.currentTarget.value)} />
        </label>
        <label>
          <span>
            Build inputs, one path or glob per line from the repository root (<code>services/api/**</code>, <code>package.json</code>); a deploy rebuilds only when they, the Dockerfile or the build args change. Empty = the whole build context. Build args may use <code>{"${SOURCE_COMMIT}"}</code> (last commit touching the inputs) and <code>{"${MAURICE_GIT_SHA}"}</code> (deployed commit, rebuilds every commit).
          </span>
          <textarea id="sf-build-inputs" class="mono" style={{ "min-height": "60px" }} value={buildInputs()} onInput={(e) => setBuildInputs(e.currentTarget.value)} />
        </label>
      </Show>
      <div class="row">
        <label>
          Health command (empty = default for postgres / redis-like images, <code>none</code> = off)
          <input id="sf-health-cmd" class="mono" value={healthCmd()} onInput={(e) => setHealthCmd(e.currentTarget.value)} placeholder="curl -fsS http://localhost:3000/health || exit 1" style={{ width: "360px" }} />
        </label>
        <label>
          Interval
          <input id="sf-health-interval" value={healthInterval()} onInput={(e) => setHealthInterval(e.currentTarget.value)} placeholder="10s" style={{ width: "70px" }} />
        </label>
        <label>
          Timeout
          <input id="sf-health-timeout" value={healthTimeout()} onInput={(e) => setHealthTimeout(e.currentTarget.value)} placeholder="30s" style={{ width: "70px" }} />
        </label>
        <label>
          Retries
          <input id="sf-health-retries" value={healthRetries()} onInput={(e) => setHealthRetries(e.currentTarget.value)} inputmode="numeric" placeholder="3" style={{ width: "60px" }} />
        </label>
        <label>
          Start period
          <input id="sf-health-start-period" value={healthStartPeriod()} onInput={(e) => setHealthStartPeriod(e.currentTarget.value)} placeholder="15s" style={{ width: "80px" }} />
        </label>
      </div>
      <div class="grid" style={{ "grid-template-columns": "repeat(auto-fit, minmax(260px, 1fr))" }}>
        <label>
          <span>Command, one argument per line (replaces the image's command; empty = the image's)</span>
          <textarea id="sf-command" class="mono" style={{ "min-height": "60px" }} value={command()} onInput={(e) => setCommand(e.currentTarget.value)} placeholder={"--logtostderr\n--cache_mode=true"} />
        </label>
        <label>
          <span>Ulimits, one per line: <code>name=soft[:hard]</code>, <code>-1</code> = unlimited, e.g. <code>memlock=-1:-1</code></span>
          <textarea id="sf-ulimits" class="mono" style={{ "min-height": "60px" }} value={ulimits()} onInput={(e) => setUlimits(e.currentTarget.value)} />
        </label>
      </div>
      <ExtrasFields x={extras} />
      <Show when={props.secretNames?.length}>
        <div class="muted small">Secrets in this workspace: <For each={props.secretNames}>{(n) => <code style={{ "margin-right": "6px" }}>{n}</code>}</For></div>
      </Show>
      <div class="row">
        <label>
          CPU cores (empty = unlimited)
          <input id="sf-cpu" value={cpu()} onInput={(e) => setCpu(e.currentTarget.value)} inputmode="decimal" style={{ width: "100px" }} />
        </label>
        <label>
          Memory MiB (empty = unlimited)
          <input id="sf-mem" value={memory()} onInput={(e) => setMemory(e.currentTarget.value)} inputmode="numeric" style={{ width: "120px" }} />
        </label>
        <span style={{ "margin-left": "auto" }} />
        <button class="primary" type="submit">{props.submitLabel ?? "Plan"}</button>
      </div>
      <Show when={error()}>
        <div class="error small">{error()}</div>
      </Show>
    </form>
  );
}
