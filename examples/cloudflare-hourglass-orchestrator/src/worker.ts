import { DurableObject, WorkflowEntrypoint } from "cloudflare:workers";
import { createOrchestratorApp, type ExecutionContextLike } from "./app.ts";
import { JobLedgerCore } from "./ledger-do.ts";
import { SandboxContainerCore } from "./sandbox-do.ts";
import type { DurableObjectStateLike, OrchestratorEnv } from "./types.ts";
import {
  type CodingWorkflowParams,
  runAutonomousCodingPipeline,
  type WorkflowStepRunner,
} from "./workflow.ts";

const app = createOrchestratorApp();

export class JobLedgerDO extends DurableObject {
  private readonly core: JobLedgerCore;

  constructor(ctx: DurableObjectState, env: OrchestratorEnv) {
    super(ctx, env);
    this.core = new JobLedgerCore(ctx as unknown as DurableObjectStateLike, env);
  }

  override async fetch(request: Request): Promise<Response> {
    return await this.core.fetch(request);
  }
}

export class SandboxContainer extends DurableObject {
  private readonly core: SandboxContainerCore;

  constructor(ctx: DurableObjectState, env: OrchestratorEnv) {
    super(ctx, env);
    this.core = new SandboxContainerCore(ctx as unknown as DurableObjectStateLike, env);
  }

  override async fetch(request: Request): Promise<Response> {
    return await this.core.fetch(request);
  }

  override async alarm(): Promise<void> {
    await this.core.alarm();
  }
}

export class AutonomousCodingWorkflow extends WorkflowEntrypoint {
  override async run(
    event: { payload: CodingWorkflowParams },
    step: WorkflowStepRunner,
  ): Promise<void> {
    await runAutonomousCodingPipeline(
      event.payload,
      this.env as OrchestratorEnv,
      step,
    );
  }
}

export default {
  async fetch(
    request: Request,
    env: OrchestratorEnv,
    ctx: ExecutionContextLike,
  ): Promise<Response> {
    return await app.fetch(request, env, ctx);
  },
};
