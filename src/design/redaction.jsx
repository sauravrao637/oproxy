// Hides credentials in the redacted view. Exports apply the same rules in
// `src/redaction.rs`; `tests/redaction-cases.json` keeps them in step.

const REDACTED = '••••••';

// `key=value` or `key: value` in free text, for the keys isSensitiveKey accepts.
// An unquoted value runs to the end of the line or form field, so it may hide
// too much but not too little. Key lengths are capped to keep backtracking cheap.
const SENSITIVE_PAIR = new RegExp([
  String.raw`\b(`,
  String.raw`[\w.%\[\]-]{0,64}(?:password|passwd|secret|api[_-]?key)[\w.%\[\]-]{0,64}`,
  String.raw`|[\w.%\[\]-]{0,64}token(?:%5D|\])?`,
  String.raw`|[\w-]{0,64}authorization|(?:set-)?cookie`,
  String.raw`)`,
  String.raw`(\\?["']?[ \t]*[:=][ \t]*)`,
  String.raw`(\\"[^"\\]+|"(?:[^"\\]|\\.)+|'(?:[^'\\]|\\.)+|[^&\r\n"'<>\\]+)`,
].join(''), 'gi');

// `scheme://user:password@host`
const URL_PASSWORD = /(\b[a-z][a-z0-9+.-]{0,20}:\/\/[^\s:/?#@]{0,256}:)[^\s/?#]+@/gi;

function isSensitiveKey(key) {
  const name = String(key || '').toLowerCase().replace(/[^a-z0-9]/g, '');
  return /^(set)?cookie$|(authorization|token)$|password|passwd|secret|apikey/.test(name);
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
    .replace(SENSITIVE_PAIR, (_, key, separator, value) =>
      key + separator + /^(\\"|"|')?/.exec(value)[0] + REDACTED);
}

function redactValueByKey(key, value) {
  return isSensitiveKey(key) ? REDACTED : value;
}

function redactHeaders(headers) {
  return Object.fromEntries(Object.entries(headers || {}).map(([k, v]) => [k, redactValueByKey(k, redactText(String(v)))]));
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

function redactBodyText(body, contentType = '') {
  if (!body) return body || '';
  const text = String(body);
  if (contentType.toLowerCase().includes('json') || /^\s*[\[{]/.test(text)) {
    try {
      return JSON.stringify(redactJsonValue(JSON.parse(text)), null, 2);
    } catch {}
  }
  return redactText(text);
}

Object.assign(window, {
  REDACTED,
  isSensitiveKey,
  redactHeaders,
  redactBodyText,
  redactJsonValue,
  redactText,
  redactValueByKey,
});
