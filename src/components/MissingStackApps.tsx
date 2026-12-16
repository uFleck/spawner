import { useCallback, useId, useState, type FormEvent } from "react";
import type { StackMissing } from "../api";
import { Dialog } from "./ConcludeDialog";

interface Props {
  missing: StackMissing[];
  disabled: boolean;
  provideCheckout: (repo: string, remote: string | null) => Promise<void>;
}

export function MissingStackApps({ missing, disabled, provideCheckout }: Props) {
  const formId = useId();
  const [repo, setRepo] = useState<string | null>(null);
  const [remote, setRemote] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const close = useCallback(() => {
    if (!busy) setRepo(null);
  }, [busy]);

  async function provide(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!repo || busy) return;
    setBusy(true);
    setError(null);
    try {
      await provideCheckout(repo, remote.trim() || null);
      setRepo(null);
    } catch (problem) {
      setError(String(problem));
    } finally {
      setBusy(false);
    }
  }

  if (!missing.length && !repo) return null;
  return (
    <>
      {[...new Set(missing.map((app) => app.repo))].map((name) => {
        const apps = missing.filter((app) => app.repo === name);
        const checkoutProvided = apps.some((app) => app.checkoutProvided);
        return (
          <div className="st-missing" key={name}>
            <i className="ph ph-warning" aria-hidden="true" />
            <span>{checkoutProvided ? "Missing from the provided checkout" : "Missing from the worktree and main checkout"} ({name}): {apps.map((app) => app.app).join(", ")}</span>
            {!checkoutProvided && (
              <button
                type="button"
                className="btn btn-ghost sm"
                disabled={disabled || busy}
                onClick={() => { setRepo(name); setRemote(""); setError(null); }}
              >
                Provide main checkout
              </button>
            )}
          </div>
        );
      })}
      {repo && (
        <Dialog
          tone="ask"
          icon="ph ph-git-branch"
          title={`Provide a main checkout for ${repo}`}
          lead="Spawner saves a separate checkout of the default branch. Enter the Git URL if Spawner can't already find the repo on this machine."
          onClose={close}
          footer={(
            <>
              <button type="button" className="btn btn-ghost" disabled={busy} onClick={close}>Cancel</button>
              <button type="submit" form={formId} className="btn btn-primary" disabled={busy}>
                {busy ? "Creating checkout…" : "Create checkout"}
              </button>
            </>
          )}
        >
          <form id={formId} className="st-checkout-form" onSubmit={(event) => void provide(event)}>
            <label htmlFor={`${formId}-remote`}>Git URL</label>
            <input id={`${formId}-remote`} data-first value={remote} onChange={(event) => setRemote(event.target.value)} disabled={busy} />
            {error && <p className="dlg-note danger" role="alert">{error}</p>}
          </form>
        </Dialog>
      )}
    </>
  );
}
