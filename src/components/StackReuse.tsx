import type { Project } from "../api";

export interface ReuseState {
  on: boolean;
  projectId: string | null;
}

export function reuseProject(projects: Project[], state: ReuseState): string | null {
  if (!state.on) return null;
  return projects.find((project) => project.id === state.projectId)?.id ?? projects[0]?.id ?? null;
}

export function ReuseOption({ projects, state, onChange, disabled }: {
  projects: Project[];
  state: ReuseState;
  onChange: (state: ReuseState) => void;
  disabled?: boolean;
}) {
  const selected = reuseProject(projects, state);
  if (!projects.length) return null;
  return (
    <>
      <label className="reuse-opt">
        <input
          type="checkbox"
          checked={selected !== null}
          disabled={disabled}
          onChange={(event) => onChange({ ...state, on: event.target.checked })}
        />
        <span>Use for new worktrees{projects.length === 1 && ` of ${projects[0].repo}`}</span>
      </label>
      {selected && projects.length > 1 && (
        <select aria-label="Repository for new worktrees" value={selected} disabled={disabled}
          onChange={(event) => onChange({ on: true, projectId: event.target.value })}>
          {projects.map((project) => <option key={project.id} value={project.id}>{project.repo}</option>)}
        </select>
      )}
    </>
  );
}
