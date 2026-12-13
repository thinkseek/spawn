// The remote job a task waits on now (`/api/missions` task `remote`, issue
// #729): whether a lease still beats, whether a retry is queued, or whether
// the job stopped without a successor. Pure: the page only says what the
// ledger and the task state already say.

import { clockTime, relativeTime } from "./format.ts";
import type { TaskRemote, TaskRemoteJob } from "./missions.ts";

export type RemoteTone = "info" | "warning" | "muted" | "success";

/** Whether the job is being worked on now: leased, its lease (renewed by
 * every node beat) has not expired, and it is inside its wall clock. */
export function remoteJobRunning(job: Pick<TaskRemoteJob, "state" | "lease_expires_ms" | "leased_at_ms" | "timeout_ms">, now: number): boolean {
  if (job.state !== "leased") return false;
  if (job.lease_expires_ms === null || job.lease_expires_ms <= now) return false;
  if (job.leased_at_ms !== null && job.timeout_ms !== null && now >= job.leased_at_ms + job.timeout_ms) {
    return false;
  }
  return true;
}

/** Whether the job will not move the task: a dead letter, a lease or result
 * grace that passed, or a retry past its queue deadline. */
export function remoteJobStalled(
  job: Pick<TaskRemoteJob, "state" | "lease_expires_ms" | "grace_until_ms" | "queue_deadline_ms">,
  now: number,
): boolean {
  switch (job.state) {
    case "dead_letter":
      return true;
    case "leased":
      return job.lease_expires_ms !== null && job.lease_expires_ms <= now;
    case "result_pending":
      return job.grace_until_ms !== null && job.grace_until_ms <= now;
    case "queued":
      return job.queue_deadline_ms !== null && job.queue_deadline_ms <= now;
    default:
      return false;
  }
}

function owner(job: TaskRemoteJob, locale: "en" | "zh"): string {
  return job.node ?? (locale === "zh" ? "等待节点" : "waiting for a node");
}

/** The in-flight line for one job: what it is doing, on which node, and when
 * it was queued or until when its lease beats. */
export function remoteJobWords(
  job: TaskRemoteJob,
  locale: "en" | "zh",
  now: number,
): { text: string; tone: RemoteTone } {
  const zh = locale === "zh";
  const node = owner(job, locale);
  switch (job.state) {
    case "queued":
      return {
        text: zh
          ? `重试已排队 · ${node} · 入队 ${clockTime(job.enqueued_at_ms)}`
          : `retry queued · ${node} · enqueued ${clockTime(job.enqueued_at_ms)}`,
        tone: remoteJobStalled(job, now) ? "warning" : "info",
      };
    case "leased":
      if (remoteJobRunning(job, now)) {
        return {
          text: zh
            ? `远端作业运行中 · ${node} · 租约有效至 ${clockTime(job.lease_expires_ms)}`
            : `remote job running on ${node} · lease until ${clockTime(job.lease_expires_ms)}`,
          tone: "success",
        };
      }
      return {
        text: zh
          ? `租约已过期，未收到结果 · ${node} · ${relativeTime(job.lease_expires_ms, locale, now)}`
          : `lease expired with no result · ${node} · ${relativeTime(job.lease_expires_ms, locale, now)}`,
        tone: "warning",
      };
    case "result_pending":
      return {
        text: zh
          ? `结果上传中 · ${node} · 宽限至 ${clockTime(job.grace_until_ms)}`
          : `result uploading · ${node} · grace until ${clockTime(job.grace_until_ms)}`,
        tone: remoteJobStalled(job, now) ? "warning" : "info",
      };
    case "dead_letter":
      return {
        text: zh
          ? `远端作业已死信，无后继计划 · ${node} · 需恢复`
          : `remote job dead-lettered, no successor plan · ${node} · recover`,
        tone: "warning",
      };
    case "completed":
      return {
        text: zh ? `远端作业已完成，等待收集 · ${node}` : `remote job completed, awaiting collection · ${node}`,
        tone: "muted",
      };
    case "fallback_local":
      return {
        text: zh ? `已回退到本机执行 · ${node}` : `fell back to this host · ${node}`,
        tone: "muted",
      };
    case "cancelled":
      return { text: zh ? "远端作业已取消" : "remote job cancelled", tone: "muted" };
    default:
      return { text: zh ? `远端作业 ${job.state}` : `remote job ${job.state}`, tone: "muted" };
  }
}

/** The one line a task's detail shows for the job it waits on now: the
 * stalled job first (it is what needs the owner), else the gate of a
 * reported task, else the agent job. Null when the task has no remote job. */
export function taskRemoteLine(
  remote: TaskRemote | null | undefined,
  now: number,
  locale: "en" | "zh",
  taskState?: string,
): { text: string; tone: RemoteTone } | null {
  if (!remote) return null;
  const jobs: Array<{ job: TaskRemoteJob; gate: boolean }> = [];
  if (remote.gate) jobs.push({ job: remote.gate, gate: true });
  if (remote.agent) jobs.push({ job: remote.agent, gate: false });
  const stalled = jobs.find(({ job }) => remoteJobStalled(job, now));
  if (stalled) return remoteJobWords(stalled.job, locale, now);
  const waitingOnGate = taskState === "reported" || taskState === "accepted";
  const chosen =
    (waitingOnGate ? jobs.find(({ gate }) => gate) : undefined) ??
    jobs.find(({ job }) => remoteJobRunning(job, now)) ??
    jobs[0];
  return chosen ? remoteJobWords(chosen.job, locale, now) : null;
}
