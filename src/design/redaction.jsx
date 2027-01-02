const { formatJson } = window;
// Hides credentials in the redacted view. Exports apply the same rules in
// `src/redaction.rs`; `tests/redaction-cases.json` keeps them in step.

const REDACTED = '[redacted]';

// `key=value` or `key: value` in free text, for the keys isSensitiveKey accepts.
// An unquoted value runs to the end of the line or form field, so it may hide
// too much but not too little. Key lengths are capped to keep backtracking cheap.
const SENSITIVE_PAIR = new RegExp([
  String.raw`\b(`,
  String.raw`[\w.%\[\]-]{0,64}(?:password|passwd|passphrase|secret|api[_-]?key|private[_-]?key)[\w.%\[\]-]{0,64}`,
  String.raw`|[\w.%\[\]-]{0,64}(?:token|pwd)(?:%5D|\])?`,
  String.raw`|[\w-]{0,64}authorization|(?:set-)?cookie`,
  String.raw`)`,
  String.raw`(\\?["']?[ \t]*[:=][ \t]*)`,
  String.raw`(\\"[^"\\]+|"(?:[^"\\]|\\.)+|'(?:[^'\\]|\\.)+|[^&\r\n"'<>\\]+)`,
].join(''), 'gi');

// `scheme://user:password@host`
const URL_PASSWORD = /(\b[a-z][a-z0-9+.-]{0,20}:\/\/[^\s:/?#@]{0,256}:)[^\s/?#]+@/gi;

// Login codes and signatures in a query string. These names are too common
// elsewhere, such as `code` in JSON errors.
const URL_SECRET = /([?&](?:code|code_verifier|sig|[\w-]{0,64}signature)=)[^&#\s"'<>\\]+/gi;

// A signed or encrypted JSON web token.
const JWT = /\beyJ[\w-]{8,}(?:\.[\w-]*){2,4}/g;

// `<name attribute="…">value</`
const XML_ELEMENT = /(<(?:[\w.-]+:)?([\w.-]+)(?:\s[^<>]*)?>)(?:<!\[CDATA\[[^\]]*\]\]>|[^<]+)<\//g;

function isSensitiveKey(key) {
  const name = String(key || '').toLowerCase().replace(/[^a-z0-9]/g, '');
  return /^(set)?cookie$|(authorization|token|pwd)$|password|passwd|passphrase|secret|apikey|privatekey/.test(name);
}

// Multipart forms put a field's name and value on separate lines.
function redactMultipart(text) {
  if (!text.startsWith('--')) return text;
  return text.split('\n--').map(field => {
    const crlf = field.indexOf('\r\n\r\n');
    const lf = field.indexOf('\n\n');
    const headersEnd = crlf >= 0 ? crlf + 4 : lf >= 0 ? lf + 2 : 0;
    const headers = field.slice(0, headersEnd);
    const name = / name="([^"]*)"/.exec(headers)?.[1];
    if (!isSensitiveKey(name)) return field;
    return headers + REDACTED + (field.endsWith('\r') ? '\r' : '');
  }).join('\n--');
}

function redactText(text) {
  return redactMultipart(text)
    .replace(URL_PASSWORD, `$1${REDACTED}@`)
    .replace(URL_SECRET, `$1${REDACTED}`)
    .replace(JWT, REDACTED)
    .replace(XML_ELEMENT, (element, open, name) =>
      isSensitiveKey(name) ? `${open}${REDACTED}</` : element)
    .replace(SENSITIVE_PAIR, (_, key, separator, value) =>
      key + separator + /^(\\"|"|')?/.exec(value)[0] + REDACTED);
}

function redactValueByKey(key, value) {
  return isSensitiveKey(key) ? REDACTED : value;
}

function redactHeaders(headers) {
  return headersFromEntries(headerEntries(headers).map(([k, v]) => [k, redactValueByKey(k, redactText(v))]));
}

// A header sent several times, such as Set-Cookie, holds a list of values.
function headerEntries(headers) {
  return Object.entries(headers || {}).flatMap(([name, value]) =>
    [].concat(value).map(one => [name, String(one)]));
}

function headersFromEntries(entries) {
  const headers = {};
  for (const [name, value] of entries) {
    headers[name] = Object.hasOwn(headers, name) ? [].concat(headers[name], value) : value;
  }
  return headers;
}

/** Headers as people edit them: one `Name: value` on each line. */
const headersToText = headers => headerEntries(headers).map(([name, value]) => `${name}: ${value}`).join('\n');

const HEADER_LINE = /^([!#$%&'*+.^_`|~\w-]+)\s*:\s*(.*)$/;

/** Reads what `headersToText` wrote. Throws if a line is not a header. */
function headersFromText(text) {
  const lines = text.split('\n').map(line => line.trim()).filter(Boolean);
  return headersFromEntries(lines.map(line => {
    const [, name, value] = HEADER_LINE.exec(line) || [];
    if (!name) throw new Error(`Write each header as "Name: value", not "${line}"`);
    return [name, value];
  }));
}

function headerValues(headers, name) {
  return headerEntries(headers).filter(([key]) => key.toLowerCase() === name).map(([, value]) => value);
}

// The recorder stores any body that is not valid UTF-8 as base64. That includes
// readable text in another charset, or UTF-8 cut mid-character by the capture
// limit, so decode those for display. Other compressed or binary bodies return null.
function decodeTextCapture(message, contentType) {
  if (!message?.body_encoding) return message?.body || '';
  const encoded = headerValues(message.headers, 'content-encoding').some(value =>
    !['', 'identity'].includes(value.trim().toLowerCase()));
  const mime = contentType.split(';')[0].trim().toLowerCase();
  if (encoded || !/^text\/|[/+](json|xml|javascript|x-www-form-urlencoded)$|^multipart\/form-data$/.test(mime)) return null;
  const charset = /charset\s*=\s*"?([^\s;"]+)/i.exec(contentType)?.[1] || 'utf-8';
  try {
    const bytes = Uint8Array.from(atob(message.body || ''), c => c.charCodeAt(0));
    let decoder;
    try { decoder = new TextDecoder(charset); } catch { decoder = new TextDecoder(); }
    return decoder.decode(bytes);
  } catch { return null; }
}

function redactJsonValue(value, key = '') {
  if (isSensitiveKey(key)) return REDACTED;
  if (typeof value === 'string') return redactText(value);
  if (Array.isArray(value)) return value.map(v => redactJsonValue(v));
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, redactJsonValue(v, k)]));
  }
  return value;
}

/** The same for the first token of a value, which stays if the value may be seen. */
function redactJsonText(text, key) {
  if (isSensitiveKey(key)) return JSON.stringify(REDACTED);
  if (text[0] !== '"') return text;
  const value = JSON.parse(text);
  const shown = redactText(value);
  return shown === value ? text : JSON.stringify(shown);
}

function redactBodyText(body, contentType = '') {
  if (!body) return body || '';
  const text = String(body);
  if (contentType.toLowerCase().includes('json') || /^\s*[\[{]/.test(text)) {
    try {
      return formatJson(text, redactJsonText);
    } catch (error) {
      // A browser that cannot cope with the JSON cannot find its secrets either.
      if (!(error instanceof SyntaxError)) return REDACTED;
    }
  }
  return redactText(text);
}

Object.assign(window, {
  REDACTED,
  headerEntries,
  headerValues,
  decodeTextCapture,
  headersFromEntries,
  headersToText,
  headersFromText,
  isSensitiveKey,
  redactHeaders,
  redactBodyText,
  redactJsonValue,
  redactText,
  redactValueByKey,
});
