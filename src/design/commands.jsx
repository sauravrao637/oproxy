/* Commands for a terminal that send a request again, the clipboard, and wording. */

function shellQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

/** Headers that belong to one connection, or that every client writes itself. */
const CONNECTION_HEADERS = new Set([
  'host', 'content-length', 'connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization',
  'proxy-connection', 'te', 'trailer', 'transfer-encoding', 'upgrade',
]);

function isReplayableHeader(name) {
  const key = String(name || '').toLowerCase();
  return !CONNECTION_HEADERS.has(key) && key !== 'x-oproxy-admin-token';
}

const headerOptions = headers => headers.flatMap(([name, value]) => ['-H', shellQuote(`${name}: ${value}`)]);

/** `headers` are pairs. A body with an encoding is read from a file. */
function curlCommand({ kind, method, url, headers, body, bodyEncoding }) {
  const parts = ['curl'];
  if (kind === 'grpc') parts.push('--http2');
  // `--head` allows no body, and `-X HEAD` waits for one in the reply unless told
  // that there is none.
  if (method === 'HEAD' && body) parts.push('-X HEAD --ignore-content-length', ...headerOptions([['Connection', 'close']]));
  else if (method === 'HEAD') parts.push('--head');
  else if (method !== 'GET' || body) parts.push('-X', shellQuote(method));
  if (headers.some(([name]) => name.toLowerCase() === 'accept-encoding')) parts.push('--compressed');
  // curl reads brackets in an address as a pattern.
  if (/[[\]{}]/.test(url)) parts.push('--globoff');
  parts.push(...headerOptions(headers));
  if (body && bodyEncoding) parts.push('--data-binary', shellQuote('@body.bin'));
  else if (body) parts.push('--data-raw', shellQuote(body));
  return [...parts, shellQuote(url)].join(' ');
}

/**
 * websocat makes the handshake itself, and wants the address before the headers. It
 * sends each line that it reads as a text message, so others cannot be given to it.
 */
function websocatCommand({ url, headers, frames = [] }) {
  const own = headers.filter(([name]) => !/^sec-websocket-(key|version|extensions|accept)$/i.test(name));
  const command = [shellQuote(url), ...headerOptions(own)].join(' ');
  const isLine = ({ opcode, payload }) => opcode === 'text' && !/[\r\n]/.test(payload);
  if (!frames.length || !frames.every(isLine)) return `websocat ${command}`;
  const lines = frames.map(({ payload }) => shellQuote(payload)).join(' ');
  return `printf '%s\\n' ${lines} | websocat --no-close ${command}`;
}

function copyText(text) {
  if (navigator.clipboard?.writeText) navigator.clipboard.writeText(text).catch(() => fallbackCopy(text));
  else fallbackCopy(text);
}

function fallbackCopy(text) {
  const area = document.createElement('textarea');
  area.value = text;
  area.style.position = 'fixed';
  area.style.opacity = '0';
  document.body.appendChild(area);
  area.select();
  document.execCommand('copy');
  area.remove();
}

/** `1 entry`, `2 entries` */
const plural = (count, one, many = `${one}s`) => `${count.toLocaleString()} ${count === 1 ? one : many}`;

Object.assign(window, { plural, shellQuote, isReplayableHeader, curlCommand, websocatCommand, copyText });
