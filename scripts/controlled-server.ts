// Starts the application against the simulated GitHub, for browser tests and measurement.
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

export interface ControlledServer {
  app: string;
  control(command: Record<string, unknown>): Promise<Record<string, number>>;
  stop(): Promise<void>;
}

export async function startServer(
  profile: "debug" | "release",
  args: string[],
): Promise<ControlledServer> {
  const suffix = process.platform === "win32" ? ".exe" : "";
  const child = spawn(
    `target/${profile}/examples/controlled_server${suffix}`,
    ["--port", "0", "--github-port", "0", ...args],
    { stdio: ["ignore", "pipe", "inherit"] },
  );
  const line = await new Promise<string>((resolve, reject) => {
    createInterface({ input: child.stdout }).once("line", resolve);
    child.once("error", reject);
    child.once("exit", (code) => reject(new Error(`controlled server exited with ${code}`)));
  });
  const urls = JSON.parse(line) as { app: string; github: string };
  return {
    app: urls.app,
    async control(command) {
      const response = await fetch(`${urls.github}/control`, {
        method: "POST",
        body: JSON.stringify(command),
      });
      return (await response.json()) as Record<string, number>;
    },
    stop: () =>
      new Promise((resolve) => {
        child.once("exit", () => resolve());
        child.kill();
      }),
  };
}
