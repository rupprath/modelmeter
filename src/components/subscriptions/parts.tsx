import { useEffect, useRef, useState, type ReactNode } from "react";
import { CircleCheck, CircleX, Copy, Info, LoaderCircle } from "lucide-react";
import type { ClaudeOpenedSignIn } from "../../lib/subscriptions";
import "./subscriptions.css";

export const Spinner = ({ size = 12 }: { size?: number }) => (
  <LoaderCircle className="cs-spin" size={size} aria-hidden="true" />
);

export type LineTone = "ok" | "err" | "info" | "busy";

/** One sentence about an action or a state, announced when it appears. */
export function Line({ tone, children }: { tone: LineTone; children: ReactNode }) {
  const Icon = { ok: CircleCheck, err: CircleX, info: Info }[tone === "busy" ? "info" : tone];
  return (
    <div className={`cs-line ${tone}`} role={tone === "err" ? "alert" : "status"}>
      {tone === "busy" ? <Spinner size={13} /> : <Icon size={13} aria-hidden="true" />}
      <div>{children}</div>
    </div>
  );
}

function CommandBox({ command }: { command: string }) {
  const [copied, setCopied] = useState<"ok" | "failed" | null>(null);
  const timer = useRef<number>();
  useEffect(() => () => window.clearTimeout(timer.current), []);

  const copy = async () => {
    window.clearTimeout(timer.current);
    try {
      await navigator.clipboard.writeText(command);
      setCopied("ok");
      timer.current = window.setTimeout(() => setCopied(null), 2500);
    } catch {
      setCopied("failed");
    }
  };

  return (
    <>
      <div className="cs-command">
        <code>{command}</code>
        <button type="button" className="mm-btn" onClick={() => void copy()}>
          <Copy size={12} aria-hidden="true" /> Copy command
        </button>
      </div>
      <div className="cs-copied" role="status">
        {copied === "ok" && "Copied"}
        {copied === "failed" && "Could not reach the clipboard. Select the command to copy it."}
      </div>
    </>
  );
}

/** What to do after `openClaudeSignIn`: always with the command, first and foremost if no window opened. */
export function SignInCommand({ opened }: { opened: ClaudeOpenedSignIn }) {
  const where = opened.shell === "powershell" ? "PowerShell" : "a terminal";
  return (
    <div className={`cs-signin${opened.opened ? "" : " cs-prominent"}`}>
      <div role="status">
        {opened.opened ? (
          <>
            Claude Code’s sign-in opened in its own window. Finish it there and in your browser. If no
            window appeared, run this in {where}:
          </>
        ) : (
          <>
            <strong>Run this command in {where} to sign in.</strong> It opens Claude Code’s own
            sign-in in your browser.
          </>
        )}
      </div>
      <CommandBox command={opened.command} />
    </div>
  );
}
