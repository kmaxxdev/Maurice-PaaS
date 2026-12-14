import { For, Show, createResource, createSignal } from "solid-js";
import { Env } from "../gen/maurice/v1/common_pb";
import type { Plan } from "../gen/maurice/v1/common_pb";
import type { VariableChange } from "../gen/maurice/v1/variables_pb";
import { variables, errorText } from "../api";
import { envLabel, envTone } from "../env";

/**
 * Variables of a workspace: plain values templates use as `${NAME}`. Setting or deleting
 * one stores it at once; the services that use it change only when the returned plans
 * (one per environment) are applied.
 */
export function Variables(props: { workspaceId: string; environments: Env[]; onPlan: (p: Plan) => void }) {
  const [list, { refetch }] = createResource(() => props.workspaceId, async (id) => (await variables.list({ workspaceId: id })).variables);
  const [name, setName] = createSignal("");
  const [value, setValue] = createSignal("");
  const [scope, setScope] = createSignal<Env>(Env.UNSPECIFIED);
  const [msg, setMsg] = createSignal("");
  const [change, setChange] = createSignal<VariableChange | null>(null);

  function show(what: string, c: VariableChange) {
    setChange(c);
    setMsg(c.plans.length || c.rebuild.length ? what : `${what}; no service uses it`);
    if (c.plans.length) props.onPlan(c.plans[0]);
    refetch();
  }

  async function save(e: Event) {
    e.preventDefault();
    setMsg("");
    try {
      const c = await variables.set({ workspaceId: props.workspaceId, environment: scope(), name: name(), value: value() });
      show(`${name()} (${envLabel(scope())}) stored`, c);
      setName("");
      setValue("");
    } catch (err) {
      setMsg(errorText(err));
    }
  }

  async function remove(environment: Env, n: string) {
    setMsg("");
    try {
      show(`${n} (${envLabel(environment)}) deleted`, await variables.delete({ workspaceId: props.workspaceId, environment, name: n }));
    } catch (err) {
      setMsg(errorText(err));
    }
  }

  return (
    <div class="section card">
      <h2 style={{ "margin-bottom": "10px" }}>Variables</h2>
      <p class="muted small" style={{ margin: "0 0 8px" }}>
        Plain values for templates: an env value <code>template:https://${"${"}API_HOST{"}"}/v1</code> or a build arg <code>VITE_API_URL=https://${"${"}API_HOST{"}"}</code>. Environment variables override shared ones by name. Nothing secret here: use Secrets.
      </p>
      <Show when={list()?.length} fallback={<p class="muted small">No variables.</p>}>
        <table>
          <thead><tr><th>Scope</th><th>Name</th><th>Value</th><th /></tr></thead>
          <tbody>
            <For each={list()}>
              {(v) => (
                <tr>
                  <td><span class={`pill ${envTone(v.environment)}`}>{envLabel(v.environment)}</span></td>
                  <td><code>{v.name}</code></td>
                  <td class="mono small">{v.value}</td>
                  <td><button class="danger" onClick={() => remove(v.environment, v.name)}>Delete</button></td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </Show>
      <form class="inline" onSubmit={save} style={{ "margin-top": "10px" }}>
        <label>
          Scope
          <select id="var-env" value={String(scope())} onChange={(e) => setScope(Number(e.currentTarget.value) as Env)}>
            <option value={String(Env.UNSPECIFIED)}>shared</option>
            <For each={props.environments}>{(e) => <option value={String(e)}>{envLabel(e)}</option>}</For>
          </select>
        </label>
        <label>
          Name
          <input id="var-name" value={name()} onInput={(e) => setName(e.currentTarget.value)} placeholder="API_HOST" required pattern="[A-Za-z_][A-Za-z0-9_]*" />
        </label>
        <label>
          Value
          <input id="var-value" class="mono" value={value()} onInput={(e) => setValue(e.currentTarget.value)} placeholder="api.example.com" />
        </label>
        <button type="submit">Set</button>
        <Show when={msg()}>
          <span class="small">{msg()}</span>
        </Show>
      </form>
      <Show when={change()}>
        {(c) => (
          <div class="small" style={{ "margin-top": "8px" }}>
            <For each={c().plans}>{(p, i) => <button onClick={() => props.onPlan(p)}>Review plan {i() + 1} of {c().plans.length}</button>}</For>
            <For each={c().rebuild}>{(r) => <div class="muted">{r}: build args use it; deploy to rebuild</div>}</For>
          </div>
        )}
      </Show>
    </div>
  );
}
