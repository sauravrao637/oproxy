import sys

import requests

reply = requests.post(sys.argv[1], data=sys.stdin.buffer.read(), timeout=20)
sys.stdout.buffer.write(reply.content)
