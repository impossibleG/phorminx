// A stand-in integration app for trying Phorminx Integrations by hand, and a
// small reference for apps that implement docs/ADR-021-INTEGRATIONS.md.
//
//   node scripts/mock-integration.mjs [--id mock-vault] [--name "Mock Vault"] [--deny]
//
// It registers in %LOCALAPPDATA%\Phorminx\integrations, signs status answers,
// accepts pairing after printing the code (or declines with --deny), lists a
// vault-like action set and prints every trigger. Ctrl+C removes its file.
// Listens on 127.0.0.1 only. Nothing it receives is stored.

import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';

const args = process.argv.slice(2);
const option = (name, fallback) => {
  const index = args.indexOf(name);
  return index >= 0 && args[index + 1] ? args[index + 1] : fallback;
};
const id = option('--id', 'mock-vault');
const name = option('--name', 'Mock Vault');
const deny = args.includes('--deny');

const {publicKey, privateKey} = crypto.generateKeyPairSync('ed25519');
// The raw 32 key bytes are the last 32 bytes of the SPKI encoding.
const rawPublicKey = publicKey.export({type: 'spki', format: 'der'}).subarray(-32);

const state = {locked: false, tokens: new Set(), pairs: new Map(), seenKeys: new Map()};
const actions = () => [
  {id: 'lock', label: 'Lock now', when: 'unlocked'},
  {id: 'save', label: 'Save secret', when: 'unlocked'},
  {id: 'unlock', label: 'Unlock', when: 'locked'},
  {id: 'open', label: `Open ${name}`, when: 'always'},
];

function send(res, status, body, headers = {}) {
  const text = body === undefined ? '' : JSON.stringify(body);
  res.writeHead(status, {'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(text), ...headers});
  res.end(text);
}

function bearer(req) {
  const value = req.headers.authorization ?? '';
  return value.startsWith('Bearer ') ? value.slice(7) : null;
}

const server = http.createServer((req, res) => {
  // Loopback only: refuse other Host headers and any browser Origin.
  const port = server.address().port;
  if (req.headers.host !== `127.0.0.1:${port}` || req.headers.origin) return send(res, 403, {error: 'forbidden_host'});
  let size = 0;
  req.on('data', (chunk) => { size += chunk.length; if (size > 8192) req.destroy(); });
  req.on('end', () => {
    const token = bearer(req);
    const authorized = token !== null && state.tokens.has(token);
    const url = req.url ?? '';
    if (req.method === 'GET' && url === '/v1/status') {
      const challenge = req.headers['x-integration-challenge'] ?? '';
      const body = JSON.stringify({v: 1, id, version: '0.1.0', locked: state.locked, paired: authorized});
      const digest = crypto.createHash('sha256').update(body).digest('hex');
      const signature = crypto.sign(null, Buffer.from(`phorminx-integration-status-v1\n${challenge}\n${digest}`), privateKey);
      res.writeHead(200, {'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body), 'X-Integration-Signature': signature.toString('base64')});
      return res.end(body);
    }
    if (req.method === 'POST' && url === '/v1/pair') {
      const pairId = crypto.randomBytes(12).toString('base64url');
      const code = String(crypto.randomInt(0, 1_000_000)).padStart(6, '0');
      state.pairs.set(pairId, {code, decided: null, expires: Date.now() + 120_000});
      console.log(`\nPairing request. Code ${code}. ${deny ? 'Declining' : 'Approving'} in 3 seconds...`);
      setTimeout(() => { const pair = state.pairs.get(pairId); if (pair) pair.decided = deny ? 'denied' : 'approved'; }, 3000);
      return send(res, 202, {pair_id: pairId, code, expires_in: 120});
    }
    const pairMatch = url.match(/^\/v1\/pair\/([A-Za-z0-9_-]{1,64})$/);
    if (req.method === 'GET' && pairMatch) {
      const pair = state.pairs.get(pairMatch[1]);
      if (!pair || pair.expires < Date.now()) return send(res, 410, {error: 'expired'});
      if (pair.decided === 'denied') { state.pairs.delete(pairMatch[1]); return send(res, 403, {error: 'denied'}); }
      if (pair.decided !== 'approved') return send(res, 202, {status: 'pending'});
      state.pairs.delete(pairMatch[1]);
      const issued = `mock_${crypto.randomBytes(24).toString('base64url')}`;
      state.tokens.add(issued);
      console.log('Paired with Phorminx.');
      return send(res, 200, {token: issued, scopes: actions().map((action) => `trigger:${action.id}`)});
    }
    if (!authorized) return send(res, 401, {error: 'unauthorized', message: 'Pair again.'});
    if (req.method === 'DELETE' && url === '/v1/pair') {
      state.tokens.delete(token);
      console.log('Phorminx unpaired.');
      return send(res, 204);
    }
    if (req.method === 'GET' && url === '/v1/actions') return send(res, 200, actions());
    const trigger = url.match(/^\/v1\/trigger\/([a-z0-9][a-z0-9_-]{0,31})$/);
    if (req.method === 'POST' && trigger) {
      const key = req.headers['idempotency-key'];
      if (key && state.seenKeys.has(key)) return send(res, 202, state.seenKeys.get(key), {'Idempotent-Replayed': 'true'});
      const action = trigger[1];
      if (!actions().some((a) => a.id === action)) return send(res, 404, {error: 'unknown_action'});
      if (action === 'lock') state.locked = true;
      if (action === 'unlock') state.locked = false;
      const result = {status: 'accepted', action};
      if (key) state.seenKeys.set(key, result);
      console.log(`Trigger: ${action} (body ${size} bytes)${state.locked ? ' [locked]' : ''}`);
      return send(res, 202, result);
    }
    return send(res, 404, {error: 'not_found'});
  });
});

const folder = path.join(process.env.LOCALAPPDATA ?? '.', 'Phorminx', 'integrations');
const file = path.join(folder, `${id}.json`);
server.listen(0, '127.0.0.1', () => {
  const port = server.address().port;
  fs.mkdirSync(folder, {recursive: true});
  fs.writeFileSync(file, JSON.stringify({v: 1, id, name, port, pid: process.pid, public_key: rawPublicKey.toString('base64')}));
  console.log(`${name} is registered as "${id}" on 127.0.0.1:${port}. Open Phorminx > Integrations. Ctrl+C to stop.`);
});

function stop() {
  try { fs.unlinkSync(file); } catch { /* already gone */ }
  process.exit(0);
}
process.on('SIGINT', stop);
process.on('SIGTERM', stop);
