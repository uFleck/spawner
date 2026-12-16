import { useCallback, useEffect, useState } from "react";
import { isActive, type Group, type ResolvedStack, type StackApp, type StackDefinition } from "../api";
import { actions, type Snapshot, type StackConflict } from "../store";
import { IconButton } from "./IconButton";
import { MissingStackApps } from "./MissingStackApps";
import { StackEditor } from "./StackEditor";
import { ReuseOption, reuseProject, type ReuseState } from "./StackReuse";

interface Props {
  snap: Snapshot;
  group: Group;
  /** The worktree's stack, or null while it is being read for the first time. */
  stack: ResolvedStack | null;
}

const PORT_MIN = 1024;
const PORT_MAX = 65535;

/** What the checkout is, said the way the card needs it: a shared main checkout, or the worktree's own repo. */
const where = (app: StackApp) => (app.shared ? "main · shared" : app.repo);

/** A port field that commits on Enter or when it loses focus, and says why a value is refused. */
function PortEdit({ app, label, autoFocus }: { app: StackApp; label: string; autoFocus: boolean }) {
  const [value, setValue] = useState(() => String(app.port ?? app.defaultPort ?? ""));
  const port = Number(value);
  const valid = Number.isInteger(port) && port >= PORT_MIN && port <= PORT_MAX;
  const dirty = valid && port !== app.port;
  const commit = () => {
    if (!dirty) return;
    void actions.setPort(app.projectId, app.appId, port);
  };
  const hint = !valid
    ? `${PORT_MIN}–${PORT_MAX}`
    : dirty
      ? "↵ to save"
      : app.portSource === "worktree"
        ? `saved, override for ${label}`
        : "stack default";
  return (
    <div className="edit">
      <input
        type="text"
        inputMode="numeric"
        className={valid ? "" : "bad"}
        value={value}
        aria-label={`Port for ${app.app}`}
        autoFocus={autoFocus}
        onChange={(e) => setValue(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter") commit();
          if (e.key === "Escape") setValue(String(app.port ?? app.defaultPort ?? ""));
        }}
      />
      <button
        type="button"
        className="btn btn-ghost sm"
        disabled={app.defaultPort == null || app.portSource !== "worktree"}
        onClick={() => {
          if (app.defaultPort == null) return;
          setValue(String(app.defaultPort));
          void actions.setPort(app.projectId, app.appId, null);
        }}
      >
        Default {app.defaultPort ?? "—"}
      </button>
      <span className={`hint${valid ? (dirty ? " dirty" : "") : " bad"}`} title="Enter or leaving the field saves; Esc puts the saved port back">
        {hint}
      </span>
    </div>
  );
}

/** A busy port inside a stack row or the no-stack picker, with the next free port on offer. */
function ConflictNotice({
  app,
  conflict,
  busy,
  onUse,
  onEdit,
}: {
  app: string;
  conflict: StackConflict;
  busy?: boolean;
  onUse: () => void;
  onEdit?: () => void;
}) {
  return (
    <div className="cf" role="alert">
      <span>
        <i className="ph-fill ph-warning-circle" /> Port <b>{conflict.port}</b> is in use
        {conflict.holder ? ` by ${conflict.holder}` : ""}. {app} didn’t start.
      </span>
      <button type="button" className="btn btn-ghost sm" disabled={busy} onClick={onUse}>
        Use {conflict.free} and start
      </button>
      {onEdit ? (
        <button type="button" className="btn btn-ghost sm" disabled={busy} onClick={onEdit}>
          Edit port
        </button>
      ) : null}
    </div>
  );
}

/** One app of the stack: what it is, where it runs, its port, and how to run or stop just it. */
function StackRow({
  snap,
  app,
  editing,
  focus,
  label,
  local,
  worktree,
  onEditPort,
}: {
  snap: Snapshot;
  app: StackApp;
  editing: boolean;
  focus: boolean;
  label: string;
  local: boolean;
  /** The worktree group id, for the "start it again" after a port move. */
  worktree: string;
  onEditPort: () => void;
}) {
  const state = snap.states[app.instance];
  const kind = state?.kind ?? "idle";
  const live = isActive(state);
  const conflict = snap.stackConflicts[app.instance];
  const livePort = snap.ports[app.instance] ?? null;
  // A running app keeps the port it started on; the card offers the next start's port beside it.
  const port = live ? (livePort ?? app.port) : app.port;
  const stale = live && app.port != null && livePort != null && livePort !== app.port;
  const override = app.portSource === "worktree";
  const defaultName = local ? "Stack default" : "Repo default";
  return (
    <li className="st-app" data-state={kind} data-conflict={conflict ? "" : undefined}>
      <span className="dot" />
      <div className="meta">
        <div className="nm">{app.app}</div>
        <div className="sub">
          <span className="kind">{app.kind}</span>
          <span>· {where(app)}</span>
          <span>· {app.mode === "task" ? "task" : live ? kind : conflict ? "blocked" : "stopped"}</span>
          {stale ? (
            <span className="stale" title={`This run started on :${livePort}; the next start uses :${app.port}`}>
              restart → :{app.port}
            </span>
          ) : null}
        </div>
        {editing && app.portSettable ? <PortEdit app={app} label={label} autoFocus={focus} /> : null}
      </div>
      {/* Fixed columns (port, tag, run) so the controls line up from card to card; the port itself opens the browser. */}
      <div className="acts">
        {port != null ? (
          <>
            <a
              className="port"
              href="#"
              title={app.url ? `Open ${app.url}` : `Open :${port}`}
              onClick={(e) => {
                e.preventDefault();
                void actions.openPort(port);
              }}
            >
              :{port}
              <i className="ph ph-arrow-up-right" />
            </a>
            <span
              className={`tag${override ? " ov" : ""}`}
              title={
                override
                  ? `Override for ${label}, kept by Spawner. ${defaultName}: ${app.defaultPort ?? "none"}`
                  : app.portSource === "detected"
                    ? "Port detected from the project"
                    : local
                      ? "Port from the local stack"
                      : "Repo default, from spawner.stack.json"
              }
            >
              {override ? "override" : app.portSource === "detected" ? "detected" : "default"}
            </span>
          </>
        ) : (
          <span className="port none" title={app.portSettable ? "The app picks its own port when it starts" : `A ${app.kind} app cannot take a port`}>
            {app.portSettable ? "auto" : "no port"}
          </span>
        )}
        <IconButton
          small
          className={live ? "danger" : ""}
          icon={live ? "ph-fill ph-stop" : "ph-fill ph-play"}
          label={live ? `Stop ${app.app}` : `Run ${app.app}`}
          disabled={kind === "stopping" || snap.stackBusy}
          onClick={() => void (live ? actions.stop(app.instance) : actions.start(app.projectId, app.appId))}
        />
      </div>
      {conflict ? (
        <ConflictNotice
          app={app.app}
          conflict={conflict}
          busy={snap.stackBusy}
          onUse={() => {
            // Save first: start_stack resolves the ports on the backend, so it must see the new one.
            void (async () => {
              await actions.setPort(app.projectId, app.appId, conflict.free);
              actions.clearStackConflict(app.instance);
              await actions.startStack(worktree);
            })();
          }}
          onEdit={onEditPort}
        />
      ) : null}
      <div className="bar">
        <i />
      </div>
    </li>
  );
}

/**
 * The stack of the selected worktree: a saved or manifest stack with its apps, ports and per-app controls, or the
 * detected apps to run together and save on this Spawner when there is none yet.
 */
export function StackCard({ snap, group, stack }: Props) {
  const [editing, setEditing] = useState(false);
  /** The app whose port field should take focus when editing opens, from the conflict's "Edit port". */
  const [focus, setFocus] = useState<string | null>(null);
  /** Apps picked on the no-stack card. Null means the defaults: the apps already running here, else all detected. */
  const [picked, setPicked] = useState<Set<string> | null>(null);
  const [reuse, setReuse] = useState<ReuseState>({ on: false, projectId: null });
  const [editor, setEditor] = useState(false);
  const closeEditor = useCallback(() => setEditor(false), []);
  /** The conflicted no-stack app whose port field is open. */
  const [portEdit, setPortEdit] = useState<string | null>(null);
  /** Narrow windows fold the app list to its header line, so the logs keep the height; CSS ignores it when wide. */
  const [folded, setFolded] = useState(() => matchMedia("(max-width: 959px)").matches);
  useEffect(() => {
    setPicked(null);
    setReuse({ on: false, projectId: null });
    setEditor(false);
    setPortEdit(null);
    setEditing(false);
    setFocus(null);
  }, [group.id]);

  if (!stack) {
    return (
      <section className="stack" aria-label="Stack">
        {snap.stackError ? (
          <p className="st-error" role="alert">
            <i className="ph ph-warning-circle" /> {snap.stackError}
          </p>
        ) : (
          <p className="st-loading" role="status">
            <i className="ph ph-circle-notch spin" /> Reading the stack…
          </p>
        )}
      </section>
    );
  }

  if (!stack.source) {
    const detected = stack.detected;
    // Ticked apps are the ones already running here; with nothing running, every detected app is ticked.
    const running = detected.filter((d) => isActive(snap.states[d.instance]));
    const chosen = picked ?? new Set((running.length ? running : detected).map((d) => d.instance));
    const selected = detected.filter((d) => chosen.has(d.instance));
    const selectedInstances = selected.map((d) => d.instance);
    const activeSelected = selected.filter((d) => isActive(snap.states[d.instance]));
    const reuseProjects = group.projects.filter((p) => selected.some((d) => d.projectId === p.id));
    const reuseId = reuseProject(reuseProjects, reuse);
    const conflicts = selected.flatMap((d) => {
      const conflict = snap.stackConflicts[d.instance];
      return conflict ? [{ app: d, conflict }] : [];
    });
    const toggle = (id: string) => {
      const next = new Set(chosen);
      if (next.has(id)) {
        next.delete(id);
        actions.clearStackConflict(id);
      } else {
        next.add(id);
      }
      setPicked(next);
    };
    const save = () => {
      if (!selected.length) return;
      // New definitions name apps by id, so duplicate display names stay distinct.
      const definition: StackDefinition = { apps: selected.map((d) => ({ repo: d.repo, app: d.appId })) };
      void actions.saveLocalStack(group.id, definition, reuseId);
    };
    return (
      <section className="stack" aria-label="Stack">
        <div className="nostack">
          <i className="ph ph-stack-plus" aria-hidden="true" />
          <b>No stack yet</b>
          <p>
            Spawner found these apps in {group.label} ({group.projects.map((p) => p.repo).join(", ")}). Pick the ones to
            run together or save them on this Spawner.
          </p>
          <div className="picks2">
            {detected.map((d) => (
              <label className="pk" key={d.instance} title={`${d.app} · ${d.kind}${d.port != null ? ` :${d.port}` : ""}`}>
                <input type="checkbox" checked={chosen.has(d.instance)} onChange={() => toggle(d.instance)} />
                <span className="nm">{d.app}</span>
                <small>
                  {d.kind}
                  {d.port != null ? ` :${d.port}` : ""}
                </small>
              </label>
            ))}
            {detected.length === 0 && <span className="muted">No service app found in this worktree.</span>}
          </div>
          {running.length > 0 && detected.length > running.length ? (
            <p className="pick-note">
              <i className="ph ph-info" aria-hidden="true" /> Ticked are the apps running here; tick the rest to add
              them.
            </p>
          ) : null}
          {conflicts.length > 0 && (
            <div className="ns-conflicts">
              {conflicts.map(({ app: d, conflict }) => (
                <div className="ns-conflict" key={d.instance}>
                  <ConflictNotice
                    app={d.app}
                    conflict={conflict}
                    busy={snap.stackBusy}
                    onUse={() => {
                      void (async () => {
                        await actions.setPort(d.projectId, d.appId, conflict.free);
                        actions.clearStackConflict(d.instance);
                        await actions.startStack(group.id, selectedInstances);
                      })();
                    }}
                    onEdit={() => setPortEdit(d.instance)}
                  />
                  {portEdit === d.instance ? <PortEdit app={d} label={group.label} autoFocus /> : null}
                </div>
              ))}
            </div>
          )}
          {detected.length > 0 ? (
            <div className="reuse-row">
              <ReuseOption projects={reuseProjects} state={reuse} onChange={setReuse} disabled={snap.stackBusy} />
            </div>
          ) : null}
          <div className="row2">
            <button
              type="button"
              className="btn btn-primary sm"
              disabled={selectedInstances.length === 0 || snap.stackBusy}
              onClick={() => selectedInstances.length > 0 && void actions.startStack(group.id, selectedInstances)}
            >
              <i className={snap.stackBusy ? "ph ph-circle-notch spin" : "ph-fill ph-play"} />
              Run selected
            </button>
            {activeSelected.length > 0 ? (
              <button
                type="button"
                className="btn btn-ghost sm"
                disabled={snap.stackBusy}
                onClick={() => void actions.stopStack(group.id, selectedInstances)}
              >
                <i className="ph-fill ph-stop" />
                Stop selected
              </button>
            ) : null}
            <button
              type="button"
              className="btn btn-ghost sm"
              disabled={selectedInstances.length === 0 || snap.stackBusy}
              onClick={save}
            >
              <i className="ph ph-stack-plus" />
              Save as stack
            </button>
          </div>
        </div>
        {snap.stackError ? (
          <p className="st-error" role="alert">
            <i className="ph ph-warning-circle" /> {snap.stackError}
          </p>
        ) : null}
      </section>
    );
  }

  const local = stack.source.kind === "local";
  const repo = stack.source.repo;
  const sourceText = local
    ? "saved on this Spawner"
    : `${repo ? `${repo}/` : ""}spawner.stack.json${stack.source.committed === false ? " · new, not committed" : ""}`;
  const sourceTitle = local
    ? "Saved by Spawner for this checkout; not written to the repo"
    : (stack.source.file ?? sourceText);
  const live = stack.apps.filter((a) => isActive(snap.states[a.instance])).length;
  const opens = stack.apps.filter((a) => stack.open.includes(a.app) && isActive(snap.states[a.instance]));
  // The port editor needs every row; a busy port shows just its own row while folded, so the logs keep their room.
  const shut = folded && !editing;
  const conflicted = stack.apps.some((a) => snap.stackConflicts[a.instance]);
  return (
    <section className={`stack${shut ? " folded" : ""}${conflicted ? " has-cf" : ""}`} aria-label="Stack">
      <div className="st-h">
        <span className="st-title">Stack</span>
        <span className="st-name">{stack.name ?? "Spawner stack"}</span>
        <span className="st-from" title={sourceTitle}>
          {sourceText}
        </span>
        <span className="st-sum">
          {live ? `${live}/${stack.apps.length} running` : `${stack.apps.length} app${stack.apps.length === 1 ? "" : "s"} · ready`}
        </span>
        <span className="grow" />
        {opens.map((a) => {
          const port = snap.ports[a.instance] ?? a.port;
          return port != null ? (
            <button key={a.instance} type="button" className="btn btn-ghost sm" onClick={() => void actions.openPort(port)}>
              <i className="ph ph-globe" />
              Open {a.app}
            </button>
          ) : null;
        })}
        {stack.definition && (
          <button type="button" className="btn btn-ghost sm" aria-label="Edit stack" title="Edit stack"
            disabled={snap.stackBusy} onClick={() => setEditor(true)}>
            <i className="ph ph-stack" />
            <span className="lbl">Edit stack</span>
          </button>
        )}
        <button
          type="button"
          className="btn btn-ghost sm"
          aria-label={editing ? "Done editing ports" : "Edit ports"}
          title={editing ? "Done editing ports" : "Edit ports"}
          aria-pressed={editing}
          onClick={() => {
            setFocus(null);
            setEditing(!editing);
          }}
        >
          <i className={editing ? "ph ph-check" : "ph ph-pencil-simple"} />
          <span className="lbl">{editing ? "Done" : "Edit ports"}</span>
        </button>
        <IconButton
          small
          className="st-fold"
          icon="ph-bold ph-caret-down"
          label={shut ? "Show the stack's apps" : "Fold the stack"}
          aria-expanded={!shut}
          onClick={() => setFolded(!shut)}
        />
      </div>

      <ul className="st-apps">
        {stack.apps.map((app) => (
          <StackRow
            key={app.instance}
            snap={snap}
            app={app}
            editing={editing}
            focus={focus === app.instance}
            label={group.label}
            local={local}
            worktree={group.id}
            onEditPort={() => {
              setFocus(app.instance);
              setEditing(true);
            }}
          />
        ))}
      </ul>

      {editing && (
        <p className="editfoot">
          <i className="ph ph-info" />
          A change here is an override for <b>{group.label}</b>, kept by Spawner and never committed. It applies at the
          next start.{" "}
          {local ? (
            <>
              Stack defaults live in the local copy saved on this Spawner; agents set the same thing with{" "}
              <code>hub_set_port</code>.
            </>
          ) : (
            <>
              Repo defaults live in <code>{repo ?? stack.label}/spawner.stack.json</code>; agents set the same thing with{" "}
              <code>hub_set_port</code>.
            </>
          )}
        </p>
      )}
      <MissingStackApps
        missing={stack.missing}
        disabled={snap.stackBusy}
        provideCheckout={(repo, remote) => actions.provideStackCheckout(group.id, repo, remote)}
      />
      {snap.stackError ? (
        <p className="st-error" role="alert">
          <i className="ph ph-warning-circle" /> {snap.stackError}
        </p>
      ) : null}
      {editor && stack.definition ? (
        <StackEditor key={group.id} snap={snap} group={group} stack={stack} definition={stack.definition} onClose={closeEditor} />
      ) : null}
    </section>
  );
}
