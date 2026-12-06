"""Create a real agy conversation using Tyde's pre-profile ACP registration."""
import json
import subprocess
import sys

class SeedError(Exception):
    pass


def seed():
    workspace, server, catalog, journal = sys.argv[1:]
    with subprocess.Popen(
        ["agy", "acp", "--disable-telemetry"],
        cwd=workspace,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    ) as process:
        def send(message):
            process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
            process.stdin.flush()

        def call(request_id, method, params):
            send({"id": request_id, "method": method, "params": params})
            for line in process.stdout:
                message = json.loads(line)
                if "method" in message and "id" in message:
                    send({
                        "id": message["id"],
                        "error": {"code": -32601, "message": "No tools expected during seed"},
                    })
                elif message.get("id") == request_id and "method" not in message:
                    if "error" in message:
                        raise SeedError(f"{method} failed: {message['error'].get('code')}")
                    return message["result"]
            raise SeedError(f"Antigravity exited during {method}")

        try:
            call(1, "initialize", {
                "protocolVersion": 1,
                "clientInfo": {"name": "tyde", "version": "0.9.7"},
            })
            session = call(2, "session/new", {
                "cwd": workspace,
                "mcpServers": [{
                    "name": server, "command": "python3", "args": [catalog, journal], "env": [],
                }],
            })["sessionId"]
            call(3, "session/set_config_option", {
                "sessionId": session, "configId": "model", "value": "gemini-4-neon",
            })
            result = call(4, "session/prompt", {
                "sessionId": session,
                "prompt": [{"type": "text", "text": "Reply TYDE_LEGACY_READY without calling tools."}],
            })
            if result["stopReason"] != "end_turn":
                raise SeedError("Antigravity did not finish seeding the legacy conversation")
        finally:
            process.stdin.close()
            process.stdout.read()
        if process.wait():
            raise SeedError("Legacy Antigravity process did not close cleanly")
        return session


try:
    print(seed())
except SeedError as error:
    sys.exit(str(error))
except Exception as error:
    sys.exit(f"Legacy ACP seed client failed: {type(error).__name__}")
