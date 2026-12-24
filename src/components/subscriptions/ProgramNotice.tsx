import { useState } from "react";
import { Link } from "react-router-dom";
import { TriangleAlert } from "lucide-react";
import { resumeClaudeChecks, setClaudeProgramPath, type ClaudeProgram } from "../../lib/subscriptions";
import { errorText } from "../../pages/providers/helpers";
import { ADD_SUBSCRIPTION } from "./format";
import { Line, Spinner } from "./parts";

/**
 * Trouble with the Claude Code program itself, which concerns every
 * subscription. Renders nothing while there is none.
 */
export function ProgramNotice({
  program,
  onProgram,
  onLookAgain,
  announce,
  withLocation = false,
}: {
  program: ClaudeProgram;
  onProgram: (program: ClaudeProgram) => void;
  onLookAgain: () => Promise<void>;
  announce: (text: string) => void;
  /** Offer the field for its location here, rather than a link to it. */
  withLocation?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const run = async (action: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await action();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const resume = () =>
    run(async () => {
      const next = await resumeClaudeChecks();
      onProgram(next);
      if (!next.checks_halted) announce("Checks have resumed.");
    });

  const { problem, checks_halted: halted } = program;
  if (!problem && !halted) return null;

  return (
    <section className="cs-banner warn" aria-label="Claude Code">
      <TriangleAlert className="cs-banner-icon" size={16} aria-hidden="true" />
      <div className="cs-grow">
        <div className="cs-banner-row">
          <div className="cs-grow">
            <div className="cs-strong">
              {problem ? "Claude Code cannot be used" : "Usage checks are stopped"}
            </div>
            <div className="cs-banner-text">{problem ?? halted?.message}</div>
          </div>
          <div className="cs-actions">
            {problem && !withLocation && (
              <Link className="mm-btn cs-linkbtn" to={ADD_SUBSCRIPTION}>Set its location</Link>
            )}
            <button
              type="button"
              className="mm-btn"
              aria-disabled={busy}
              onClick={() => void (problem ? run(onLookAgain) : resume())}
            >
              {busy && <Spinner />} Check again
            </button>
          </div>
        </div>
        {error && <Line tone="err">{error}</Line>}
        {problem && withLocation && (
          <LocationForm program={program} onProgram={onProgram} announce={announce} />
        )}
      </div>
    </section>
  );
}

function LocationForm({
  program,
  onProgram,
  announce,
}: {
  program: ClaudeProgram;
  onProgram: (program: ClaudeProgram) => void;
  announce: (text: string) => void;
}) {
  const [path, setPath] = useState(program.custom_path ?? "");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const save = async (next: string | null) => {
    if (saving) return;
    setSaving(true);
    setError(null);
    try {
      const result = await setClaudeProgramPath(next);
      if (next === null) setPath("");
      onProgram(result);
      announce(result.problem ?? `Claude Code ${result.version ?? ""} can be used.`);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <form
      className="cs-location"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        if (path.trim()) void save(path.trim());
      }}
    >
      <label className="cs-label" htmlFor="cs-program-path">Location of Claude Code</label>
      <div className="cs-inline">
        <input
          id="cs-program-path"
          className="mm-input mm-mono"
          spellCheck={false}
          autoComplete="off"
          placeholder="Full path of the claude program"
          value={path}
          aria-invalid={error ? true : undefined}
          aria-describedby={error ? "cs-program-err" : undefined}
          onChange={(e) => {
            setPath(e.target.value);
            setError(null);
          }}
        />
        <button type="submit" className="mm-btn" disabled={!path.trim()} aria-disabled={saving}>
          {saving && <Spinner />} Use this location
        </button>
        {program.custom_path && (
          <button type="button" className="mm-btn" aria-disabled={saving} onClick={() => void save(null)}>
            Find it automatically
          </button>
        )}
      </div>
      {error && <div id="cs-program-err"><Line tone="err">{error}</Line></div>}
    </form>
  );
}
