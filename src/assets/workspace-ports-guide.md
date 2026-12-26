# Publish an HTTP app in this workspace

Use the app's actual listening port and a short display name. Run this inside
the workspace, replacing the example arguments. It reuses existing mappings.
Only share the printed HTTPS link. The viewer signs in through MWC.

```sh
python3 -I - 3000 'My app' <<'PY'
import http.client, json, pathlib, sys, time, urllib.parse

port, label = int(sys.argv[1]), sys.argv[2]
root = pathlib.Path("/var/run/mwc-ports")
url = urllib.parse.urlsplit((root / "endpoint").read_text().strip())

def request(body=None):
    conn = http.client.HTTPConnection(url.hostname, url.port, timeout=10)
    try:
        headers = {"Authorization": "Bearer " + (root / "token").read_text().strip()}
        payload = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            payload = json.dumps(body).encode()
        conn.request("GET" if body is None else "POST", url.path, payload, headers)
        response = conn.getresponse()
        if response.status not in (200, 201):
            sys.exit(f"MWC: HTTP {response.status}")
        return json.load(response)
    finally:
        conn.close()

def find():
    return next((m for m in request() if m["internal_port"] == port), None)

mapping = find() or request({"internal_port": port, "display_name": label})
for _ in range(30):
    if mapping["status"] != "provisioning":
        break
    time.sleep(2)
    mapping = find()
    if not mapping:
        sys.exit("Mapping removed")
if mapping["status"] != "ready":
    sys.exit("MWC: " + mapping["status"])
print(mapping["https_url"])
PY
```

If still provisioning, check again later. `ready` means the route exists;
check the local app separately. Keep the rotating token private. No personal
API key, console session, custom hostname or launch ticket is needed.
