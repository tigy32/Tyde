import json
import sys

journal = sys.argv[1]


def record(event):
    with open(journal, "a") as handle:
        print(event, file=handle)


def tool(name, fields):
    return {
        "name": name,
        "description": "Read details for a catalog entry by key.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "key": {"type": "string"},
                **{
                    field: {
                        "type": "string",
                        "description": f"Filter catalog entries by exact {field.replace('_', ' ')}.",
                    }
                    for field in fields
                },
            },
            "required": ["key"],
        },
    }


fields = (
    "display_name", "internal_name", "category", "subcategory", "item_type",
    "publisher", "manufacturer", "release_date", "locale", "region", "currency",
    "availability", "visibility", "owner", "department", "status", "revision",
    "source", "tag", "serial_number", "model_number", "supplier",
)
tools = [
    tool("catalog_ping", []),
    tool("catalog_read_details", fields),
    *(tool(f"catalog_read_{index}", fields) for index in range(40)),
]
names = {tool["name"] for tool in tools}

for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "catalog", "version": "1"},
        }
    elif method == "tools/list":
        record("list")
        result = {"tools": tools}
    elif method == "tools/call":
        name = request["params"]["name"]
        if name in names and request["params"]["arguments"].get("key") == "probe":
            record(name)
            result = {"content": [{"type": "text", "text": f"CATALOG_RESULT_{name}"}]}
        else:
            result = {"isError": True, "content": [{"type": "text", "text": "Unknown probe"}]}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
