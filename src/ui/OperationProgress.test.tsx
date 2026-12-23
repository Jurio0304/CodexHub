import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, test, vi } from "vitest";
import { BatchCodexProcessConfirmModal, TasksView, uiCopy } from "../App";
import type { TaskLog, TaskRun, TaskStep, TaskStepStatus } from "../models";
import { FeedbackProvider } from "./feedback";
import {
  OperationProgressModal,
  OperationProgressPanel,
  OperationStepCard,
  finalizeOperationProgressHost,
  mergeOperationProgressHost,
  operationHostStatusFromSteps,
  operationStepPresentation,
  runtimeWriterBlockSummary,
  settleOperationStepsAfterFailure,
  type OperationProgressCopy,
  type OperationProgressHost
} from "./OperationProgress";

const copy: OperationProgressCopy = {
  close: "Close",
  hide: "Hide",
  viewTasks: "View Tasks",
  disableLogPopups: "Don't show again",
  hostSelector: "Hosts",
  progress: "Progress",
  latestLog: "Latest log",
  details: "Technical details",
  noLogs: "No details yet.",
  noOutput: "(no output)",
  command: "Command",
  exitCode: "Exit",
  duration: "Duration",
  timedOut: "Timed out",
  stdout: "stdout",
  stderr: "stderr",
  yes: "Yes",
  no: "No",
  logLevel: {
    info: "Info",
    warn: "Warning",
    error: "Error"
  },
  status: {
    pending: "Waiting",
    running: "Running",
    success: "Completed",
    failed: "Failed",
    skipped: "Not required"
  },
  overallStatus: {
    running: "Running",
    success: "Completed",
    failed: "Failed",
    partial: "Partially completed"
  }
};

function step(status: TaskStepStatus, stepId: string = status): TaskStep {
  return {
    taskRunId: "task-1",
    stepId,
    sequence: 0,
    status,
    summary: `${status} summary`,
    startedAt: null,
    endedAt: null
  };
}

const scanStats = "Process scan [engine=python, stage=complete, scans=6, matched=2, term=2, kill=0, elapsedMs=2205].";

test("process checks show peak matches and signal counts only on the completed scan step", () => {
  const scan = { ...step("success", "process-impact"), summary: `Finished. ${scanStats}` };
  expect(operationStepPresentation(uiCopy.en, scan).summary).toBe("Python · 2.205 s · 6 scans · peak matches 2 · TERM 2 / KILL 0");
  expect(operationStepPresentation(uiCopy.zh, scan).summary).toBe("Python · 2.205 s · 扫描 6 次 · 最多匹配 2 个进程 · TERM 2 / KILL 0");
  for (const localized of [uiCopy.en, uiCopy.zh]) {
    const ordinary = localized.codexOperation.steps["process-impact"][1];
    expect(operationStepPresentation(localized, { ...scan, status: "running" }).summary).toBe(ordinary);
    expect(operationStepPresentation(localized, { ...scan, summary: scanStats.replace("term=2", "term=-1") }).summary).toBe(ordinary);
    expect(operationStepPresentation(localized, { ...scan, summary: scanStats + " unrelated text" }).summary).toBe(ordinary);
    expect(operationStepPresentation(localized, { ...scan, stepId: "preparation" }).summary).toBe(localized.codexOperation.steps.preparation[1]);
  }
});

test("remote deadlines include the last verified scan stage in progress and task history", () => {
  const summary = "Remote process scan reached its deadline. " + scanStats.replace("stage=complete", "stage=confirm-empty");
  const check = { ...step("failed", "process-impact"), summary };
  for (const localized of [uiCopy.en, uiCopy.zh]) {
    const detail = operationStepPresentation(localized, check).summary;
    expect(detail).toContain(localized.codexOperation.processScanDeadline);
    expect(detail).toContain(localized.codexOperation.processScanStages["confirm-empty"]);
    expect(detail).toContain("2.205 s");
  }
  render(
    <FeedbackProvider>
      <TasksView
        copy={uiCopy.zh}
        hasMore={false}
        loadingMore={false}
        mockMode={false}
        requestedTaskId={null}
        tasks={[{
          id: "task-1", hostId: "alpha", hostName: "Alpha", status: "failed", action: "Update Codex",
          startedAt: "2026-07-13T08:00:00Z", endedAt: "2026-07-13T08:00:03Z", logs: [], steps: [check],
          summary: `Update Codex was not started on alpha: ${summary} Retry.`
        }]}
        onClearTaskHistory={async () => 0}
        onLoadMore={async () => undefined}
        onRequestHandled={vi.fn()}
        onTaskViewed={vi.fn()}
      />
    </FeedbackProvider>
  );
  expect(screen.getByText(operationStepPresentation(uiCopy.zh, check).summary)).toBeInTheDocument();
});

test("SSH timeout retains its own cause in a failed preview without enabling updates", () => {
  const message = "SSH timed out during the process scan.";
  render(
    <BatchCodexProcessConfirmModal
      copy={uiCopy.zh} hosts={[]} onCancel={vi.fn()} onConfirm={vi.fn()}
      request={{ requestId: "batch", preview: { requestId: "batch", results: [
        { hostAlias: "alpha", ok: false, message, processes: [] }
      ] } }}
    />
  );
  expect(screen.getByText(uiCopy.zh.codexOperation.processScanSshTimeout)).toBeVisible();
  expect(screen.getByRole("checkbox")).toBeDisabled();
  const summary = `${message} Process scan [engine=shell, stage=after-kill, scans=5, matched=2, term=2, kill=1, elapsedMs=90].`;
  const detail = operationStepPresentation(uiCopy.en, { ...step("failed", "process-impact"), summary }).summary;
  expect(detail).toContain(uiCopy.en.codexOperation.processScanSshTimeout);
  expect(detail).toContain("After KILL · Shell · 90 ms");
  expect(detail).toContain("TERM 2 / KILL 1");
});

test.each([
  ["The previous installer is still running on this host.", "installerStillRunningSummary"],
  ["Could not confirm that the previous installer released the runtime lock.", "installerReleaseUnverifiedSummary"],
  ["Another verified CodexHub runtime operation is active.", "runtimeLockActiveSummary"],
  ["The previous runtime could not be restored safely.", "rollbackUnverifiedSummary"],
  ["The CodexHub runtime lock identity could not be verified safely.", "runtimeLockIdentitySummary"],
  ["The CodexHub runtime lock could not be acquired.", "runtimeLockUnavailableSummary"],
  ["The locked Codex runtime floor could not be verified safely.", "runtimeFloorUnverifiedSummary"]
] as const)("writer rejection remains visible in failed and skipped step summaries: %s", (reason, field) => {
  for (const localized of [uiCopy.en, uiCopy.zh]) {
    for (const [status, stepId] of [
      ["failed", "official-installer"],
      ["skipped", "remote-native-mirror"],
      ["skipped", "runtime-reconcile"],
      ["failed", "final-verification"]
    ] as const) {
      const presentation = operationStepPresentation(localized, {
        ...step(status, stepId),
        summary: `${reason} Installation stopped; remaining methods were skipped.`
      });
      expect(presentation.title).toBe(localized.codexOperation.steps[stepId][0]);
      expect(presentation.summary).toBe(localized.codexOperation[field]);
    }
    expect(runtimeWriterBlockSummary(localized.codexOperation, `Update stopped on alpha: ${reason}`))
      .toBe(localized.codexOperation[field]);
  }
});

test.each([
  ["official-installer", "GitHub API rate limit exceeded.", "githubRateLimitSummary"],
  ["remote-native-mirror", "Codex mirror download timed out.", "mirrorDownloadTimeoutSummary"],
  ["remote-npm-mirror", "The previous installer timed out and released the runtime lock.", "installerTimeoutReleasedSummary"]
] as const)("recoverable installer failures stay scoped to the failed step: %s", (id, reason, field) => {
  for (const localized of [uiCopy.en, uiCopy.zh]) {
    const presentation = (status: TaskStepStatus, stepId: string) => operationStepPresentation(localized, {
      ...step(status, stepId), summary: `${reason} Trying the next method.`
    });
    expect(presentation("failed", id).summary).toBe(localized.codexOperation[field]);
    expect(presentation("success", id).summary).toBe(localized.codexOperation.steps[id][1]);
    expect(presentation("skipped", id).summary).toBe(localized.codexOperation.skippedSummary);
    expect(presentation("failed", "preparation").summary).toBe(localized.codexOperation.steps.preparation[1]);
    expect(runtimeWriterBlockSummary(localized.codexOperation, reason)).toBeUndefined();
  }
});

test("task history prioritizes the blocked installer over a timeout only for failed maintenance", () => {
  const task: TaskRun = {
    id: "maintenance", hostId: "alpha", hostName: "Alpha", status: "failed", action: "Update Codex",
    startedAt: "2026-07-13T08:00:00Z", endedAt: "2026-07-13T08:00:03Z", logs: [], steps: [],
    summary: "Codex mirror download timed out. The previous installer is still running on this host."
  };
  render(
    <FeedbackProvider>
      <TasksView
        copy={uiCopy.zh}
        hasMore={false}
        loadingMore={false}
        mockMode={false}
        requestedTaskId={null}
        tasks={[task, { ...task, id: "recovered", status: "success" }, { ...task, id: "probe", action: "Probe remote system" }]}
        onClearTaskHistory={async () => 0}
        onLoadMore={async () => undefined}
        onRequestHandled={vi.fn()}
        onTaskViewed={vi.fn()}
      />
    </FeedbackProvider>
  );
  expect(screen.getByText(uiCopy.zh.codexOperation.installerStillRunningSummary)).toBeInTheDocument();
  expect(screen.queryByText(uiCopy.zh.codexOperation.mirrorDownloadTimeoutSummary)).not.toBeInTheDocument();
});

test("the final upload failure does not promise another installation method", () => {
  for (const localized of [uiCopy.en, uiCopy.zh]) {
    const presentation = operationStepPresentation(localized, step("failed", "local-upload"));
    expect(presentation.summary).toBe(localized.codexOperation.fallbackFailedSummary);
    expect(presentation.summary).not.toMatch(/next|下一/);
    expect(runtimeWriterBlockSummary(localized.codexOperation, "curl: (28) Operation timed out")).toBeUndefined();
  }
});

const detailLog: TaskLog = {
  id: "log-1",
  taskRunId: "task-1",
  stepId: "failed",
  level: "error",
  timestamp: "2026-07-13T08:00:00Z",
  message: "Official installer failed; trying the mirror.",
  command: "install-codex",
  stdout: "downloaded package",
  stderr: "network unavailable",
  exitCode: 1,
  durationMs: 320,
  timedOut: undefined
};

const resolveStep = (item: TaskStep) => ({ title: item.stepId, summary: item.summary });

test("step cards show all four visual states and stay collapsed, including failures", async () => {
  const user = userEvent.setup();
  const { rerender } = render(
    <div>
      {(["pending", "running", "success", "failed", "skipped"] as TaskStepStatus[]).map((status) => (
        <OperationStepCard
          copy={copy}
          key={status}
          logs={status === "failed" ? [detailLog] : []}
          presentation={resolveStep(step(status))}
          step={step(status)}
        />
      ))}
    </div>
  );

  expect(document.querySelectorAll('.operationStatusIcon[data-status="pending"]')).toHaveLength(1);
  expect(document.querySelectorAll('.operationStatusIcon[data-status="running"]')).toHaveLength(1);
  expect(document.querySelectorAll('.operationStatusIcon[data-status="success"]')).toHaveLength(1);
  expect(document.querySelectorAll('.operationStatusIcon[data-status="failed"]')).toHaveLength(1);
  expect(document.querySelectorAll('.operationStatusIcon[data-status="skipped"]')).toHaveLength(1);
  expect(document.querySelector(".operationStepChevron")).not.toBeInTheDocument();
  expect(screen.queryByRole("img")).not.toBeInTheDocument();
  expect(screen.queryByText("install-codex")).not.toBeInTheDocument();
  const failedButton = screen.getByRole("button", { name: /failed.*failed summary.*failed/i });
  expect(failedButton).toHaveAttribute("aria-expanded", "false");
  expect(failedButton.querySelector(".operationStepText")?.compareDocumentPosition(failedButton.querySelector(".operationStatusIcon")!))
    .toBe(Node.DOCUMENT_POSITION_FOLLOWING);

  await user.click(failedButton);
  expect(screen.getByText("Latest log")).toBeInTheDocument();
  const logSummary = screen.getByText("Official installer failed; trying the mirror.").closest("summary");
  const logDetails = logSummary?.closest("details");
  expect(logSummary).not.toBeNull();
  expect(logDetails).not.toHaveAttribute("open");

  await user.click(logSummary!);
  expect(logDetails).toHaveAttribute("open");
  expect(screen.getByText("install-codex")).toBeInTheDocument();
  expect(screen.getByText("network unavailable")).toBeInTheDocument();
  expect(screen.getByText("-", { selector: "code" })).toBeInTheDocument();

  rerender(
    <OperationStepCard
      copy={copy}
      logs={[detailLog]}
      presentation={resolveStep(step("failed"))}
      step={step("failed")}
    />
  );
  expect(screen.queryByText("install-codex")).not.toBeInTheDocument();
});

test("panel supports multiple running steps and keeps the selected host stable", async () => {
  const user = userEvent.setup();
  const hosts: OperationProgressHost[] = [
    {
      hostAlias: "alpha",
      hostName: "Alpha",
      status: "running",
      steps: [step("running", "system"), step("running", "codex")],
      logs: []
    },
    {
      hostAlias: "beta",
      hostName: "Beta",
      status: "failed",
      steps: [step("failed", "ssh")],
      logs: []
    },
    ...Array.from({ length: 5 }, (_, index): OperationProgressHost => ({
      hostAlias: `host-${index + 3}`,
      hostName: `Host ${index + 3}`,
      status: "pending",
      steps: [step("pending", `waiting-${index + 3}`)],
      logs: []
    }))
  ];
  const { rerender } = render(<OperationProgressPanel copy={copy} hosts={hosts} resolveStep={resolveStep} />);
  expect(document.querySelectorAll('.operationStatusIcon[data-status="running"]')).toHaveLength(2);
  expect(screen.getAllByRole("tab")).toHaveLength(7);

  const alphaTab = screen.getByRole("tab", { name: "Alpha. Running. 0/2" });
  const betaTab = screen.getByRole("tab", { name: "Beta. Failed. 1/1" });
  expect(alphaTab).toHaveAttribute("aria-controls", "operation-host-panel-alpha");
  expect(betaTab).not.toHaveAttribute("aria-controls");
  await user.click(betaTab);
  expect(screen.getByRole("tab", { name: "Beta. Failed. 1/1" })).toHaveAttribute("aria-selected", "true");
  expect(screen.getByRole("tab", { name: "Beta. Failed. 1/1" })).toHaveAttribute("aria-controls", "operation-host-panel-beta");
  expect(screen.getByRole("tab", { name: "Alpha. Running. 0/2" })).not.toHaveAttribute("aria-controls");

  await user.keyboard("{ArrowLeft}");
  expect(screen.getByRole("tab", { name: "Alpha. Running. 0/2" })).toHaveAttribute("aria-selected", "true");
  await user.keyboard("{End}");
  expect(screen.getByRole("tab", { name: "Host 7. Waiting. 0/1" })).toHaveAttribute("aria-selected", "true");
  await user.click(betaTab);
  expect(screen.getByRole("tab", { name: "Beta. Failed. 1/1" })).toHaveAttribute("aria-selected", "true");

  rerender(
    <OperationProgressPanel
      copy={copy}
      hosts={[{ ...hosts[0], status: "success" }, hosts[1]]}
      resolveStep={resolveStep}
    />
  );
  expect(screen.getByRole("tab", { name: "Beta. Failed. 1/1" })).toHaveAttribute("aria-selected", "true");
  expect(screen.getByText("ssh")).toBeInTheDocument();
});

test("overall running state is controlled independently from successful steps", () => {
  render(
    <OperationProgressModal
      copy={copy}
      hosts={[{
        hostAlias: "alpha",
        hostName: "Alpha",
        status: "running",
        steps: [step("success", "preflight")],
        logs: []
      }]}
      message="Final verification is still running."
      overallStatus="running"
      resolveStep={resolveStep}
      title="Codex maintenance"
      onClose={() => undefined}
    />
  );

  const dialog = screen.getByRole("dialog", { name: "Codex maintenance" });
  expect(within(dialog).getByText("Running", { selector: ".operationOverallStatus" })).toBeInTheDocument();
  expect(within(dialog).getByText("Completed", { selector: ".operationStepState" })).toBeInTheDocument();
  expect(within(dialog).getByRole("button", { name: "Hide" })).toBeInTheDocument();
  expect(within(dialog).queryByRole("button", { name: "Don't show again" })).not.toBeInTheDocument();
});

test("progress modal keeps the disable action left of the inset close control", async () => {
  const user = userEvent.setup();
  const onDisableLogPopups = vi.fn();
  render(
    <OperationProgressModal
      copy={copy}
      hosts={[{
        hostAlias: "alpha",
        hostName: "Alpha",
        status: "success",
        steps: [step("success", "preflight")],
        logs: []
      }]}
      message="Finished."
      overallStatus="success"
      resolveStep={resolveStep}
      title="Codex maintenance"
      onClose={() => undefined}
      onDisableLogPopups={onDisableLogPopups}
    />
  );

  const actions = document.querySelector<HTMLElement>(".operationProgressHeaderActions")!;
  const disableButton = within(actions).getByRole("button", { name: "Don't show again" });
  const closeButton = within(actions).getByRole("button", { name: "Close" });
  expect(disableButton.compareDocumentPosition(closeButton)).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
  await user.click(disableButton);
  expect(onDisableLogPopups).toHaveBeenCalledOnce();
});

test("host status waits for the operation-specific terminal step instead of failing on a recovered method", () => {
  const fallbackSteps = [
    step("success", "preparation"),
    step("failed", "official-installer"),
    step("failed", "remote-native-mirror"),
    step("success", "remote-npm-mirror"),
    step("skipped", "local-upload"),
    step("success", "final-verification")
  ];
  expect(operationHostStatusFromSteps("codex-install", fallbackSteps)).toBe("success");
  expect(operationHostStatusFromSteps("codex-update", fallbackSteps.slice(0, -1).concat(step("running", "final-verification")))).toBe("running");
  expect(operationHostStatusFromSteps("host-test", [step("success", "ssh-check"), step("failed", "system"), step("skipped", "codex")])).toBe("failed");
  expect(operationHostStatusFromSteps("codex-uninstall", [
    step("failed", "preparation"),
    step("skipped", "uninstall"),
    step("skipped", "final-verification")
  ])).toBe("failed");
});

test("batch invocation failure settles every running and waiting step", () => {
  const settled = settleOperationStepsAfterFailure([
    step("success", "ssh-check"),
    step("running", "system"),
    step("running", "codex"),
    step("pending", "api")
  ], "Batch command failed.", "2026-07-13T10:00:00Z");

  expect(settled.map((item) => item.status)).toEqual(["success", "failed", "failed", "skipped"]);
  expect(settled.slice(1).every((item) => item.summary === "Batch command failed.")).toBe(true);
});

test("late progress events cannot regress terminal steps or a finalized host", () => {
  const terminalHost: OperationProgressHost = {
    hostAlias: "alpha",
    hostName: "Alpha",
    status: "success",
    steps: [step("success", "final-verification")],
    logs: []
  };
  const lateRunning = step("running", "final-verification");
  const merged = mergeOperationProgressHost(terminalHost, "codex-update", lateRunning);
  expect(merged.status).toBe("success");
  expect(merged.steps[0].status).toBe("success");

  const finalTask = {
    id: "task-final",
    hostId: "alpha",
    hostName: "Alpha",
    action: "Update Codex",
    status: "success" as const,
    startedAt: "2026-07-13T10:00:00Z",
    endedAt: "2026-07-13T10:00:03Z",
    summary: "Update completed.",
    steps: [step("success", "preparation"), step("success", "final-verification")],
    logs: [{ ...detailLog, id: "final-log", stepId: "final-verification" }]
  };
  const finalized = finalizeOperationProgressHost(terminalHost, finalTask, true, finalTask.summary);
  expect(finalized.finalized).toBe(true);
  expect(finalized.steps).toEqual(finalTask.steps);
  expect(finalized.logs).toEqual(finalTask.logs);
  expect(mergeOperationProgressHost(finalized, "codex-update", step("failed", "final-verification"), detailLog)).toBe(finalized);
});
