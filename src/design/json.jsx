import React from 'react';
/* JSON as text. `JSON.parse` rounds large numbers, turns `1.0` into `1` and drops
   repeated keys, so what people see or edit must not go through it. */

const JSON_TOKENS = /"[^"\\]*(?:\\.[^"\\]*)*"|[{}[\],:]|[^\s{}[\],:"]+/g;

// Any depth is fine, but indenting all of it would square the length of the text.
const MAX_INDENT = 100;

/**
 * Indents JSON and keeps every value as it is written. `show` gets the first token
 * of each value, and its key if it has one. If it returns something else, that
 * replaces the whole value. Throws if the text is not JSON.
 */
function formatJson(text, show = token => token) {
  JSON.parse(text);
  const tokens = text.match(JSON_TOKENS);
  const out = [];
  let depth = 0;
  let key;
  const newLine = () => `\n${'  '.repeat(Math.min(depth, MAX_INDENT))}`;
  for (let at = 0; at < tokens.length; at++) {
    const token = tokens[at];
    if (token === ',') {
      out.push(token, newLine());
    } else if (token === '}' || token === ']') {
      depth -= 1;
      out.push(newLine(), token);
    } else if (tokens[at + 1] === ':') {
      key = JSON.parse(token);
      out.push(token, ': ');
      at += 1;
    } else {
      const shown = show(token, key);
      key = undefined;
      out.push(shown);
      if (token !== '{' && token !== '[') continue;
      if (shown !== token) {
        at = endOfContainer(tokens, at);
      } else if (tokens[at + 1] === '}' || tokens[at + 1] === ']') {
        out.push(tokens[at += 1]);
      } else {
        depth += 1;
        out.push(newLine());
      }
    }
  }
  return out.join('');
}

function endOfContainer(tokens, at) {
  let open = 0;
  do {
    if (tokens[at] === '{' || tokens[at] === '[') open += 1;
    if (tokens[at] === '}' || tokens[at] === ']') open -= 1;
    at += 1;
  } while (open > 0);
  return at - 1;
}

/** Colours formatted JSON, and whatever else is said to be JSON. */
function highlightJson(text) {
  const kinds = { t: 'bool', f: 'bool', n: 'null', '"': 'str' };
  return text.split(/("[^"\\]*(?:\\.[^"\\]*)*(?:"(?:: )?)?|[\w.+-]+)/).map((part, i) => {
    if (i % 2 === 0) return <span key={i} className="punct">{part}</span>;
    if (part.endsWith('": ')) return <React.Fragment key={i}><span className="key">{part.slice(0, -2)}</span><span className="punct">: </span></React.Fragment>;
    return <span key={i} className={kinds[part[0]] || 'num'}>{part}</span>;
  });
}

Object.assign(window, { formatJson, highlightJson });
