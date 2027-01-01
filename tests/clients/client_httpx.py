import sys

import httpx

with httpx.Client(http2=True, timeout=20) as client:
    sys.stdout.buffer.write(client.post(sys.argv[1], content=sys.stdin.buffer.read()).content)
