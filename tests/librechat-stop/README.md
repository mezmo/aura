# Stop and reopen a quickstart conversation

Run this optional browser check before changing the quickstart LibreChat version or endpoint configuration. From the repository root, with Node 22+, npm, OpenSSL, Bash, curl and Docker Compose v2:

```sh
cd tests/librechat-stop
npm ci
node --test score.test.mjs
npx playwright install chromium
PATH="$PWD/node_modules/.bin:$PATH" bash run.sh
```

On a fresh Linux runner install the Chromium system dependencies as well (`npx playwright install --with-deps chromium`). Run only in a trusted checkout. The script uses a new Compose project, a loopback-only port, a temporary MongoDB volume and synthetic accounts. It removes the stack and volumes on exit. The CLI prints the report location. Set REPORT_DIR to choose a different directory.

The test reads the quickstart LibreChat image from docker-compose.yml and mounts quickstart/librechat.yaml. A local OpenAI-compatible fixture stands in for AURA. It sends a unique partial answer and holds the final sentence back for 15 seconds. Chromium clicks Stop and reloads the conversation. It watches for the final sentence for the fixture delay plus one second, then reloads again to catch late writes. Both reloads must restore the partial reply in the same conversation without the ending or a second generation. The check runs three times. No API key, live incidents or existing chat history are required.

This covers browser-visible history on the client side of the quickstart. It does not test real AURA orchestration, cancellation of tools or restoration after a database restart.
