// Serve the quickstart model name. Only the synthetic incident is held open.
import { createServer } from 'node:http';

const model = 'Aura Orchestrator';
const endingDelayMs = 15000;
let calls = 0;
createServer(async (req, res) => {
  const json = data => {
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify(data));
  };
  if (req.url === '/stats') return json({ calls, endingDelayMs });
  if (req.url === '/v1/models') return json({ data: [{ id: model, object: 'model' }] });
  if (req.url !== '/v1/chat/completions') return res.writeHead(404).end();
  let body = '';
  for await (const part of req) body += part;
  const input = JSON.parse(body);
  if (!input.stream) return json({ choices: [{ message: {role: 'assistant', content: 'Incident'} }] });
  const incident = input.messages.at(-1).content;
  if (typeof incident !== 'string' || !/^Incident [0-9a-f-]+$/.test(incident)) {
    return res.writeHead(400).end();
  }
  calls++;
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  const send = (content, finish_reason = null) => {
    const chunk = { id: 'chatcmpl-' + calls, object: 'chat.completion.chunk', model,
      choices: [{ index: 0, delta: { content }, finish_reason }] };
    res.write('data: ' + JSON.stringify(chunk) + '\n\n');
  };
  send('Checking ' + incident + '.');
  const timer = setTimeout(() => {
    send(' Investigation complete.', 'stop');
    res.end('data: [DONE]\n\n');
  }, endingDelayMs);
  res.on('close', () => clearTimeout(timer));
}).listen(8080);
