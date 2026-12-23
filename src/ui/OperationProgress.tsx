import { useEffect, useRef, useState } from "react";
import type { KeyboardEvent, ReactNode } from "react";
import type { HostOperationKind, TaskLog, TaskLogLevel, TaskRun, TaskStep, TaskStepStatus } from "../models";
import { ModalFrame } from "./ModalFrame";
import { usePersonalInfoMasking } from "./PersonalInfoMasking";

export type OperationOverallStatus = "running" | "success" | "failed" | "partial";

export type OperationProgressHost = {
  hostAlias: string;
  hostName: string;
  status: OperationOverallStatus | "pending";
  steps: TaskStep[];
  logs: TaskLog[];
  message?: string;
  finalized?: boolean;
};

export type OperationProgressCopy = {
  close: string;
  hide: string;
  viewTasks: string;
  disableLogPopups: string;
  hostSelector: string;
  progress: string;
  latestLog: string;
  details: string;
  noLogs: string;
  noOutput: string;
  command: string;
  exitCode: string;
  duration: string;
  timedOut: string;
  stdout: string;
  stderr: string;
  yes: string;
  no: string;
  logLevel: Record<TaskLogLevel, string>;
  status: Record<TaskStepStatus, string>;
  overallStatus: Record<OperationOverallStatus, string>;
};

export type OperationStepPresentation = {
  title: string;
  summary: string;
};

export type ProcessScanStats = {
  engine: string;
  elapsed: string;
  scans: number;
  matched: number;
  term: number;
  kill: number;
};

export type OperationStepCopy = {
  historyStep: string;
  historyStepSummary: string;
  unassignedStep: string;
  unassignedStepSummary: string;
  skippedSummary: string;
  fallbackFailedSummary: string;
  githubRateLimitSummary: string;
  mirrorDownloadTimeoutSummary: string;
  installerTimeoutReleasedSummary: string;
  installerStillRunningSummary: string;
  installerReleaseUnverifiedSummary: string;
  rollbackUnverifiedSummary: string;
  runtimeLockActiveSummary: string;
  runtimeLockIdentitySummary: string;
  runtimeLockUnavailableSummary: string;
  runtimeFloorUnverifiedSummary: string;
  processScanDeadline: string;
  processScanSshTimeout: string;
  processScanFailed: string;
  processScanStages: Record<string, string>;
  processScanStats: (stats: ProcessScanStats) => string;
  steps: Record<string, readonly [string, string]>;
};

export function runtimeWriterBlockSummary(copy: OperationStepCopy, summary: string): string | undefined {
  // Keep the writer rejection visible in both live progress and retained task history.
  const reasons: readonly (readonly [string, string])[] = [
    ["The previous installer is still running on this host.", copy.installerStillRunningSummary],
    ["Could not confirm that the previous installer released the runtime lock.", copy.installerReleaseUnverifiedSummary],
    ["The previous runtime could not be restored safely.", copy.rollbackUnverifiedSummary],
    ["Another verified CodexHub runtime operation is active.", copy.runtimeLockActiveSummary],
    ["The CodexHub runtime lock identity could not be verified safely.", copy.runtimeLockIdentitySummary],
    ["The CodexHub runtime lock could not be acquired.", copy.runtimeLockUnavailableSummary],
    ["The locked Codex runtime floor could not be verified safely.", copy.runtimeFloorUnverifiedSummary]
  ];
  return reasons.find(([message]) => summary.includes(message))?.[1];
}

// A blocked writer takes priority over any preceding download error.
export function installerFailureSummary(copy: OperationStepCopy, summary: string): string | undefined {
  const block = runtimeWriterBlockSummary(copy, summary);
  if (block) return block;
  if (summary.includes("The previous installer timed out and released the runtime lock.")) return copy.installerTimeoutReleasedSummary;
  if (summary.includes("Codex mirror download timed out.")) return copy.mirrorDownloadTimeoutSummary;
  if (summary.includes("GitHub API rate limit exceeded.")) return copy.githubRateLimitSummary;
  return undefined;
}

// Only the process step and its preview carry this bounded diagnostic suffix.
const processScanSuffix = /(?:^| )Process scan \[engine=(python|shell), stage=(preview|before-term|after-term|after-kill|confirm-empty|complete), scans=(\d{1,6}), matched=(\d{1,6}), term=(\d{1,6}), kill=(\d{1,6}), elapsedMs=(\d{1,9})\]\.$/;

export function processScanSummary(copy: OperationStepCopy, message: string, failed: boolean): string | undefined {
  const timeout = !failed ? undefined
    : /(?:^|\. )Remote process scan reached its deadline\.(?: |$)/.test(message) ? copy.processScanDeadline
    : /(?:^|\. )SSH timed out during the process scan\.(?: |$)/.test(message) ? copy.processScanSshTimeout
    : undefined;
  const match = processScanSuffix.exec(message);
  if (!match) return timeout;

  const [, engine, stage, scans, matched, term, kill, elapsedMs] = match;
  const stats = copy.processScanStats({
    engine: engine === "python" ? "Python" : "Shell",
    elapsed: Number(elapsedMs) < 1000 ? Number(elapsedMs) + " ms" : Number(elapsedMs) / 1000 + " s",
    scans: Number(scans), matched: Number(matched), term: Number(term), kill: Number(kill)
  });
  if (!failed) return stats;
  return [timeout ?? copy.processScanFailed, copy.processScanStages[stage], stats].join(" · ");
}

export function operationStepPresentation(copy: { codexOperation: OperationStepCopy }, step: TaskStep): OperationStepPresentation {
  if (step.stepId === "legacy-history") {
    return { title: copy.codexOperation.historyStep, summary: copy.codexOperation.historyStepSummary };
  }
  if (step.stepId === "unassigned-diagnostics") {
    return { title: copy.codexOperation.unassignedStep, summary: copy.codexOperation.unassignedStepSummary };
  }
  const known = copy.codexOperation.steps[step.stepId];
  const title = known?.[0] ?? step.stepId.replace(/[-_]+/g, " ");
  const method = ["official-installer", "remote-native-mirror", "remote-npm-mirror", "local-upload"].includes(step.stepId);
  let summary = known?.[1] ?? step.summary;
  if (step.status === "skipped") {
    summary = runtimeWriterBlockSummary(copy.codexOperation, step.summary) ?? copy.codexOperation.skippedSummary;
  } else if (step.stepId === "process-impact" && (step.status === "failed" || step.status === "success")) {
    summary = processScanSummary(copy.codexOperation, step.summary, step.status === "failed") ?? summary;
  } else if (step.status === "failed" && (method || step.stepId === "final-verification")) {
    summary = installerFailureSummary(copy.codexOperation, step.summary) ?? (method ? copy.codexOperation.fallbackFailedSummary : summary);
  } else if (step.status === "failed") {
    summary = runtimeWriterBlockSummary(copy.codexOperation, step.summary) ?? summary;
  }
  return { title, summary };
}

export function operationHostStatusFromSteps(
  operation: HostOperationKind,
  steps: TaskStep[]
): OperationProgressHost["status"] {
  const terminal = (status: TaskStepStatus) => status === "success" || status === "failed" || status === "skipped";
  if (operation === "host-test") {
    if (steps.length === 0 || steps.some((step) => !terminal(step.status))) return "running";
    return steps.some((step) => step.status === "failed") ? "failed" : "success";
  }

  const finalVerification = steps.find((step) => step.stepId === "final-verification");
  if (finalVerification?.status === "success") return "success";
  if (finalVerification?.status === "failed") return "failed";
  const preparation = steps.find((step) => step.stepId === "preparation");
  if (preparation?.status === "failed" && steps.every((step) => terminal(step.status))) return "failed";
  if (finalVerification?.status === "skipped" && steps.every((step) => terminal(step.status))) return "failed";
  return "running";
}

export function mergeOperationProgressHost(
  host: OperationProgressHost,
  operation: HostOperationKind,
  incomingStep: TaskStep,
  incomingLog?: TaskLog
): OperationProgressHost {
  // 最终 TaskRun 是权威快照，迟到的 IPC 事件不得再修改它。
  if (host.finalized) return host;
  const currentStep = host.steps.find((step) => step.stepId === incomingStep.stepId);
  const incomingIsPending = incomingStep.status === "pending" || incomingStep.status === "running";
  const currentIsTerminal = currentStep ? isTerminalStepStatus(currentStep.status) : false;
  const hostIsTerminal = host.status === "success" || host.status === "failed" || host.status === "partial";
  if (!currentStep && hostIsTerminal && incomingIsPending) return host;

  const mergedStep = currentStep && currentIsTerminal && incomingIsPending ? currentStep : incomingStep;
  const stepIndex = host.steps.findIndex((step) => step.stepId === incomingStep.stepId);
  const steps = stepIndex >= 0
    ? host.steps.map((step, index) => (index === stepIndex ? mergedStep : step))
    : [...host.steps, mergedStep].sort((left, right) => left.sequence - right.sequence);
  const logs = incomingLog && !host.logs.some((log) => log.id === incomingLog.id)
    ? [...host.logs, incomingLog]
    : host.logs;
  const derivedStatus = operationHostStatusFromSteps(operation, steps);
  const status = hostIsTerminal && (derivedStatus === "running" || derivedStatus === "pending")
    ? host.status
    : derivedStatus;
  return { ...host, status, steps, logs };
}

export function finalizeOperationProgressHost(
  host: OperationProgressHost,
  task: TaskRun,
  ok: boolean,
  message: string
): OperationProgressHost {
  return {
    ...host,
    status: ok ? "success" : "failed",
    steps: (task.steps ?? []).length > 0 ? task.steps : host.steps,
    logs: task.logs,
    message,
    finalized: true
  };
}

export function settleOperationStepsAfterFailure(
  steps: TaskStep[],
  message: string,
  endedAt = new Date().toISOString()
) {
  return steps.map((step) => {
    if (step.status === "running") return { ...step, status: "failed" as const, summary: message, endedAt };
    if (step.status === "pending") return { ...step, status: "skipped" as const, summary: message, endedAt };
    return step;
  });
}

function isTerminalStepStatus(status: TaskStepStatus) {
  return status === "success" || status === "failed" || status === "skipped";
}

export function OperationStatusIcon({
  status
}: {
  status: TaskStepStatus;
}) {
  return (
    <span aria-hidden="true" className="operationStatusIcon" data-status={status}>
      {status === "running" ? <i className="operationStatusSpinner" aria-hidden="true" /> : null}
      {status === "pending" || status === "skipped" ? (
        <span className="operationStatusDots" aria-hidden="true"><i /><i /><i /></span>
      ) : null}
      {status === "success" ? <span aria-hidden="true">✓</span> : null}
      {status === "failed" ? <span aria-hidden="true">×</span> : null}
    </span>
  );
}

export function OperationStepCard({
  copy,
  logs,
  presentation,
  step
}: {
  copy: OperationProgressCopy;
  logs: TaskLog[];
  presentation: OperationStepPresentation;
  step: TaskStep;
}) {
  const { maskText } = usePersonalInfoMasking();
  const [expanded, setExpanded] = useState(false);
  const contentId = `operation-step-${safeDomId(step.taskRunId)}-${safeDomId(step.stepId)}`;

  // 步骤卡先展示精简日志，单条日志再按需展开完整诊断。
  return (
    <section className="operationStepCard" data-status={step.status}>
      <button
        aria-controls={contentId}
        aria-expanded={expanded}
        aria-label={`${maskText(presentation.title)}. ${maskText(presentation.summary)}. ${copy.status[step.status]}`}
        className="operationStepSummary"
        type="button"
        onClick={() => setExpanded((current) => !current)}
      >
        <span className="operationStepText">
          <strong>{maskText(presentation.title)}</strong>
          <small>{maskText(presentation.summary)}</small>
        </span>
        <span className="operationStepState">{copy.status[step.status]}</span>
        <OperationStatusIcon status={step.status} />
      </button>
      {expanded ? (
        <div className="operationStepDetails" id={contentId}>
          <span className="operationStepDetailsTitle">{copy.latestLog}</span>
          {logs.length > 0 ? (
            <div className="codexOperationLogRows taskLogFlowRows operationStepLogRows">
              {logs.map((log) => (
                <details className="taskLogFlowRow operationStepLogEntry" data-level={log.level} key={log.id}>
                  <summary className="codexOperationLogRow" data-level={log.level}>
                    <strong>{copy.logLevel[log.level]}</strong>
                    <span>{maskText(log.message)}</span>
                  </summary>
                  <div className="taskLogFlowDetails">
                    <span className="operationStepDetailsTitle">{copy.details}</span>
                    <div className="taskLogMetaGrid">
                      <OperationDetail label={copy.command} value={maskText(log.command ?? "-")} code />
                      <OperationDetail label={copy.exitCode} value={log.exitCode ?? "-"} code />
                      <OperationDetail label={copy.duration} value={typeof log.durationMs === "number" ? `${log.durationMs} ms` : "-"} code />
                      <OperationDetail
                        label={copy.timedOut}
                        value={typeof log.timedOut === "boolean" ? (log.timedOut ? copy.yes : copy.no) : "-"}
                        code
                      />
                    </div>
                    <div className="taskLogStreamGrid">
                      <OperationDetail label={copy.stdout} value={maskText(log.stdout || copy.noOutput)} pre />
                      <OperationDetail label={copy.stderr} value={maskText(log.stderr || copy.noOutput)} pre />
                    </div>
                  </div>
                </details>
              ))}
            </div>
          ) : <p className="operationStepEmpty">{copy.noLogs}</p>}
        </div>
      ) : null}
    </section>
  );
}

export function OperationProgressPanel({
  copy,
  hosts,
  resolveStep
}: {
  copy: OperationProgressCopy;
  hosts: OperationProgressHost[];
  resolveStep: (step: TaskStep) => OperationStepPresentation;
}) {
  const { maskText } = usePersonalInfoMasking();
  const [selectedHostAlias, setSelectedHostAlias] = useState(() => hosts[0]?.hostAlias ?? "");
  const hostTabRefs = useRef(new Map<string, HTMLButtonElement>());

  useEffect(() => {
    if (hosts.some((host) => host.hostAlias === selectedHostAlias)) return;
    setSelectedHostAlias(hosts[0]?.hostAlias ?? "");
  }, [hosts, selectedHostAlias]);

  const selectedHost = hosts.find((host) => host.hostAlias === selectedHostAlias) ?? hosts[0];
  if (!selectedHost) return null;
  const selectHostFromKeyboard = (event: KeyboardEvent<HTMLButtonElement>, currentIndex: number) => {
    let nextIndex: number | null = null;
    if (event.key === "ArrowRight") nextIndex = (currentIndex + 1) % hosts.length;
    if (event.key === "ArrowLeft") nextIndex = (currentIndex - 1 + hosts.length) % hosts.length;
    if (event.key === "Home") nextIndex = 0;
    if (event.key === "End") nextIndex = hosts.length - 1;
    if (nextIndex === null) return;
    event.preventDefault();
    const nextAlias = hosts[nextIndex].hostAlias;
    setSelectedHostAlias(nextAlias);
    hostTabRefs.current.get(nextAlias)?.focus();
  };

  return (
    <div className="operationProgressPanel">
      {hosts.length > 1 ? (
        <div aria-label={copy.hostSelector} className="operationHostSelector" role="tablist">
          {hosts.map((host, index) => {
            const selected = host.hostAlias === selectedHost.hostAlias;
            const complete = host.steps.filter((step) => step.status === "success" || step.status === "failed" || step.status === "skipped").length;
            return (
              <button
                aria-controls={selected ? `operation-host-panel-${safeDomId(host.hostAlias)}` : undefined}
                aria-label={`${maskText(host.hostName)}. ${operationHostStatusLabel(copy, host.status)}. ${complete}/${host.steps.length}`}
                aria-selected={selected}
                className="operationHostTab"
                data-status={host.status}
                id={`operation-host-tab-${safeDomId(host.hostAlias)}`}
                key={host.hostAlias}
                ref={(node) => {
                  if (node) hostTabRefs.current.set(host.hostAlias, node);
                  else hostTabRefs.current.delete(host.hostAlias);
                }}
                role="tab"
                tabIndex={selected ? 0 : -1}
                type="button"
                onClick={() => setSelectedHostAlias(host.hostAlias)}
                onKeyDown={(event) => selectHostFromKeyboard(event, index)}
              >
                <HostStatusDot status={host.status} />
                <span>{maskText(host.hostName)}</span>
                <small>{complete}/{host.steps.length}</small>
              </button>
            );
          })}
        </div>
      ) : null}
      <div
        aria-labelledby={hosts.length > 1 ? `operation-host-tab-${safeDomId(selectedHost.hostAlias)}` : undefined}
        className="operationSelectedHost"
        id={`operation-host-panel-${safeDomId(selectedHost.hostAlias)}`}
        role={hosts.length > 1 ? "tabpanel" : undefined}
      >
        {hosts.length > 1 ? (
          <div className="operationSelectedHostHeader">
            <strong>{maskText(selectedHost.hostName)}</strong>
            <span>{maskText(selectedHost.message ?? "")}</span>
          </div>
        ) : null}
        <div className="operationStepList">
          {selectedHost.steps.map((step) => (
            <OperationStepCard
              copy={copy}
              key={`${step.taskRunId}:${step.stepId}`}
              logs={logsForStep(selectedHost.logs, step.stepId)}
              presentation={resolveStep(step)}
              step={step}
            />
          ))}
        </div>
      </div>
    </div>
  );
}

export function OperationProgressModal({
  copy,
  footer,
  hosts,
  message,
  onClose,
  onDisableLogPopups,
  onViewTasks,
  overallStatus,
  resolveStep,
  title
}: {
  copy: OperationProgressCopy;
  footer?: ReactNode;
  hosts: OperationProgressHost[];
  message: string;
  onClose: () => void;
  onDisableLogPopups?: () => void;
  onViewTasks?: () => void;
  overallStatus: OperationOverallStatus;
  resolveStep: (step: TaskStep) => OperationStepPresentation;
  title: string;
}) {
  const { maskText } = usePersonalInfoMasking();
  const titleId = "operation-progress-modal-title";
  return (
    <div className="modalBackdrop" role="presentation">
      <ModalFrame className="codexOperationModal operationProgressModal" titleId={titleId}>
        <header className="operationProgressHeader">
          <div className="operationProgressHeaderTitle">
            <h2 id={titleId}>{title}</h2>
            <span className="operationOverallStatus" data-status={overallStatus}>{copy.overallStatus[overallStatus]}</span>
          </div>
          <div className="operationProgressHeaderActions">
            {onDisableLogPopups ? (
              <button className="miniButton operationProgressDisableButton" type="button" onClick={onDisableLogPopups}>
                {copy.disableLogPopups}
              </button>
            ) : null}
            <button className="modalCloseButton" type="button" aria-label={copy.close} onClick={onClose}>×</button>
          </div>
        </header>
        <p aria-live="polite" className="operationProgressMessage">{maskText(message)}</p>
        <OperationProgressPanel copy={copy} hosts={hosts} resolveStep={resolveStep} />
        <div className="modalActions codexOperationActions">
          {onViewTasks ? <button className="secondaryButton" type="button" onClick={onViewTasks}>{copy.viewTasks}</button> : null}
          <button className="primaryButton" type="button" onClick={onClose}>
            {overallStatus === "running" ? copy.hide : copy.close}
          </button>
        </div>
        {footer}
      </ModalFrame>
    </div>
  );
}

function OperationDetail({
  code = false,
  label,
  pre = false,
  value
}: {
  code?: boolean;
  label: string;
  pre?: boolean;
  value: ReactNode;
}) {
  return (
    <div>
      <span>{label}</span>
      {pre ? <pre>{value}</pre> : code ? <code>{value}</code> : <span>{value}</span>}
    </div>
  );
}

function HostStatusDot({ status }: { status: OperationProgressHost["status"] }) {
  const dotStatus = status === "pending" ? "pending" : status;
  return <span aria-hidden="true" className="operationHostStatusDot" data-status={dotStatus} />;
}

function operationHostStatusLabel(copy: OperationProgressCopy, status: OperationProgressHost["status"]) {
  if (status === "pending") return copy.status.pending;
  if (status === "running") return copy.status.running;
  if (status === "success") return copy.status.success;
  if (status === "failed") return copy.status.failed;
  return copy.overallStatus.partial;
}

function logsForStep(logs: TaskLog[], stepId: string) {
  return logs.filter((log) => log.stepId === stepId);
}

function safeDomId(value: string) {
  return value.replace(/[^a-zA-Z0-9_-]/g, "-");
}
