import { spawn } from "node:child_process";
import { once } from "node:events";
import { createServer } from "node:net";

const [container, knownHosts, phase] = process.argv.slice(2);
const remote = [
  'set -eu',
  'timeout 30 /opt/mwc-ci-codex/bin/codex app-server daemon start >&2',
  'exec /opt/mwc-ci-codex/bin/codex app-server proxy --sock "$HOME/.codex/app-server-control/app-server-control.sock"',
].join("; ");
const bridge = createServer((connection) => {
  connection.pipe(child.stdin);
  child.stdout.pipe(connection);
  connection.on("error", () => finish("SSH bridge disconnected"));
});
bridge.listen(0, "127.0.0.1");
await once(bridge, "listening");

const child = spawn("docker", [
  "exec", "-i", container, "ssh", "-p", "2222", "-o", "BatchMode=yes",
  "-o", "IdentitiesOnly=yes", "-o", "ConnectTimeout=2", "-o", "StrictHostKeyChecking=yes",
  "-o", "UserKnownHostsFile=" + knownHosts, "-i", "/run/mwc-ssh/ttyd_client_key",
  "workspace@127.0.0.1", remote,
], { stdio: ["pipe", "pipe", "inherit"] });
const socket = new WebSocket("ws://127.0.0.1:" + bridge.address().port + "/rpc");

let finished = false;
function finish(error) {
  if (finished) return;
  finished = true;
  clearTimeout(deadline);
  bridge.close();
  socket.close();
  child.kill();
  if (error) {
    console.error("Native Codex handshake (" + phase + "): " + error);
    process.exitCode = 1;
  } else {
    console.log("Native Codex initialize and thread/list passed (" + phase + ")");
  }
}

function send(message) {
  socket.send(JSON.stringify({ jsonrpc: "2.0", ...message }));
}

const deadline = setTimeout(() => finish("timed out"), 45_000);
child.on("error", (error) => finish(error.message));
child.on("close", (status) => finish("process exited before reply (" + status + ")"));
child.stdin.on("error", (error) => finish(error.message));

socket.addEventListener("error", () => finish("WebSocket handshake or transport failed"));
socket.addEventListener("close", () => finish("WebSocket closed before the RPC reply"));
socket.addEventListener("open", () => {
  send({ id: 1, method: "initialize", params: { clientInfo: { name: "mwc-pressure-ci", version: "1" } } });
});
socket.addEventListener("message", (event) => {
  if (finished) return;
  let message;
  try {
    message = JSON.parse(event.data);
  } catch {
    return finish("unexpected output before the RPC reply");
  }
  if (message.id === 1) {
    if (!message.result || message.error) return finish("initialize was rejected");
    send({ method: "initialized" });
    send({ id: 2, method: "thread/list", params: { limit: 1 } });
  } else if (message.id === 2) {
    finish(message.error || !Array.isArray(message.result?.data) ? "thread/list was rejected" : null);
  }
});
