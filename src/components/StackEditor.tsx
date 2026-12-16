import { useCallback, useState } from "react";
import type { Group, ResolvedStack, StackDefinition, StackDefinitionApp } from "../api";
import { actions, type Snapshot } from "../store";
import { Dialog } from "./ConcludeDialog";
import { IconButton } from "./IconButton";

import { ReuseOption, reuseProject, type ReuseState } from "./StackReuse";

interface EnvLink {
  id: number;
  name: string;
  value: string;
}

interface Member {
  entry: StackDefinitionApp;
  label: string;
  shared: boolean;
  missing: boolean;
  selected: boolean;
  env: EnvLink[];
}

const same = (left: string, right: string) => left.toLowerCase() === right.toLowerCase();

function membersFor(groups: Group[], group: Group, stack: ResolvedStack, definition: StackDefinition): Member[] {
  const represented = new Set<string>();
  const members = definition.apps.map((entry) => {
    const resolved = stack.apps.find((app) => same(app.repo, entry.repo) && [
      app.appId, app.app, app.appId.replace(/\.[^./]+$/, ""),
    ].some((id) => same(id, entry.app)));
    if (resolved) represented.add(resolved.instance);
    return {
      entry,
      label: resolved?.app ?? entry.app,
      shared: resolved?.shared ?? false,
      missing: !resolved,
      selected: true,
      env: Object.entries(entry.env ?? {}).map(([name, value], id) => ({ id, name, value })),
    };
  });

  const mainProjects = groups
    .filter((owner) => owner.id !== group.id
      && (owner.rootId === group.rootId || owner.stackCheckoutFor === group.rootId))
    .flatMap((owner) => owner.main || owner.stackCheckoutFor ? owner.projects : []);
  const known = new Set(members.map(({ entry }) => JSON.stringify([entry.repo.toLowerCase(), entry.app.toLowerCase()])));
  for (const project of [...group.projects, ...mainProjects]) {
    for (const app of project.apps) {
      if (app.mode !== "service" || represented.has(`${project.id}::${app.id}`)) continue;
      const key = JSON.stringify([project.repo.toLowerCase(), app.id.toLowerCase()]);
      if (known.has(key)) continue;
      known.add(key);
      members.push({
        entry: { repo: project.repo, app: app.id },
        label: app.name,
        shared: !group.projects.some((own) => own.id === project.id),
        missing: false,
        selected: false,
        env: [],
      });
    }
  }
  return members;
}

export function StackEditor({ snap, group, stack, definition, onClose }: {
  snap: Snapshot;
  group: Group;
  stack: ResolvedStack;
  definition: StackDefinition;
  onClose: () => void;
}) {
  const [members, setMembers] = useState(() => membersFor(snap.groups, group, stack, definition));
  const existingReuse = stack.source?.inherited ? null : stack.source?.reuseProjectId ?? null;
  const [reuse, setReuse] = useState<ReuseState>({ on: existingReuse !== null, projectId: existingReuse });
  const [error, setError] = useState<string | null>(null);
  const close = useCallback(() => { if (!snap.stackBusy) onClose(); }, [onClose, snap.stackBusy]);
  const selected = members.filter((member) => member.selected);
  const reuseProjects = group.projects.filter((project) => selected.some((member) => same(project.repo, member.entry.repo)));

  function change(index: number, update: (member: Member) => Member) {
    setMembers((current) => current.map((member, i) => i === index ? update(member) : member));
  }

  async function save() {
    const apps = [];
    for (const { entry, env, label } of selected) {
      const names = env.map((link) => link.name);
      if (names.some((name) => !name.trim()) || new Set(names).size !== names.length) {
        setError(`Use a unique name for each environment variable in ${label}.`);
        return;
      }
      apps.push({ ...entry, env: Object.fromEntries(env.map(({ name, value }) => [name, value])) });
    }
    setError(null);
    const error = await actions.saveLocalStack(group.id, { ...definition, apps }, reuseProject(reuseProjects, reuse));
    if (error) setError(error);
    else onClose();
  }

  return (
    <Dialog tone="ask" icon="ph ph-stack" title="Edit stack"
      lead={stack.source?.kind === "manifest" ? "Save your changes as a local stack on this Spawner." : "Choose the apps and environment links for this stack."}
      onClose={close}
      footer={(
        <>
          <button type="button" className="btn btn-ghost" disabled={snap.stackBusy} onClick={close}>Cancel</button>
          <button type="button" className="btn btn-primary" data-first disabled={!selected.length || snap.stackBusy} onClick={() => void save()}>
            {snap.stackBusy ? "Saving…" : "Save stack"}
          </button>
        </>
      )}
    >
      <ul className="ste-list">
        {members.map((member, index) => (
          <li key={index} className="ste-row">
            <label className="ste-app">
              <input type="checkbox" checked={member.selected} disabled={snap.stackBusy}
                onChange={(event) => change(index, (row) => ({ ...row, selected: event.target.checked }))} />
              <span className="ste-nm">{member.label}</span>
              <small>{member.entry.repo}{member.shared ? " · main" : member.missing ? " · missing" : ""}</small>
            </label>
            {member.selected && (
              <div className="ste-env">
                {member.env.map((link) => (
                  <div className="ste-kv" key={link.id}>
                    {(["name", "value"] as const).map((field) => (
                      <input key={field} aria-label={`Environment variable ${field} for ${member.label}`}
                        placeholder={field === "name" ? "Name" : "Value"} value={link[field]} disabled={snap.stackBusy}
                        onChange={(event) => change(index, (row) => ({
                          ...row,
                          env: row.env.map((current) => current.id === link.id ? { ...current, [field]: event.target.value } : current),
                        }))} />
                    ))}
                    <IconButton small icon="ph ph-x" label={`Remove environment variable for ${member.label}`}
                      disabled={snap.stackBusy}
                      onClick={() => change(index, (row) => ({ ...row, env: row.env.filter((current) => current.id !== link.id) }))} />
                  </div>
                ))}
                <button type="button" className="btn btn-ghost sm" disabled={snap.stackBusy} onClick={() => change(index, (row) => ({
                  ...row,
                  env: [...row.env, { id: (row.env[row.env.length - 1]?.id ?? -1) + 1, name: "", value: "" }],
                }))}>Add env link</button>
              </div>
            )}
          </li>
        ))}
      </ul>
      <p className="ste-note">Use <code>{"{port:App}"}</code> for another app’s port, <code>{"{port}"}</code> for this app’s port, or <code>{"{cwd}"}</code> for its directory.</p>
      <div className="ste-reuse"><ReuseOption projects={reuseProjects} state={reuse} onChange={setReuse} disabled={snap.stackBusy} /></div>
      {error && <p className="st-error" role="alert">{error}</p>}
    </Dialog>
  );
}
