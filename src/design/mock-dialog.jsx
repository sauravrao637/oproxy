import React from 'react';
const { Toggle, Modal, Field, LocationEditor, applyTrafficKind, notifyError, headerEntries, headersFromEntries } = window;
/* The dialog that adds or changes a mock: what it matches, and what it sends. */

const EMPTY_MOCK_LOC = {
  host: null,
  path: null,
  port: null,
  protocol: null,
  query: null,
  methods: [],
  wire_protocol: null,
  application_protocol: null,
  body_mode: null,
  mode: 'glob',
};

// ─── Conversions between a rule and what the fields hold ───────────────

const headersToText = headers => headerEntries(headers).map(([name, value]) => `${name}: ${value}`).join('\n');

function headersFromText(text) {
  const lines = text.split('\n').map(line => line.trim()).filter(Boolean);
  return headersFromEntries(lines.map(line => {
    const colon = line.indexOf(':');
    if (colon < 1) throw new Error(`Write each header as "Name: value", not "${line}"`);
    return [line.slice(0, colon).trim(), line.slice(colon + 1).trim()];
  }));
}

const isContentType = ([name]) => name.toLowerCase() === 'content-type';

/** The text that Base64 stands for, or `null` where a text field would change it. */
function textFromBase64(value) {
  try {
    const bytes = Uint8Array.from(atob(value), c => c.charCodeAt(0));
    const text = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes);
    return /[\x00-\x09\x0b-\x1f\x7f]/.test(text) ? null : text;
  } catch {
    return null;
  }
}

const base64FromText = text => btoa(Array.from(new TextEncoder().encode(text), byte => String.fromCharCode(byte)).join(''));

const duration = value => Math.max(0, Math.round(Number(value) || 0));

/** For each kind of mock: how the fields start, and how to get back to a rule. */
const MOCK_KINDS = {
  http_response: {
    label: 'HTTP',
    traffic: 'http',
    blank: { status: '200', contentType: 'application/json', headers: '', body: '{"ok":true}', delay: '0' },
    read: rule => (rule.behavior?.responses || rule.responses || []).map(({ status, headers, body, delay_ms }) => ({
      status: String(status),
      contentType: headerEntries(headers).find(isContentType)?.[1] ?? '',
      headers: headersToText(headersFromEntries(headerEntries(headers).filter(entry => !isContentType(entry)))),
      body,
      delay: String(delay_ms || 0),
    })),
    write: steps => ({
      behavior: null,
      responses: steps.map(({ status, contentType, headers, body, delay }) => ({
        status: Number(status),
        headers: { ...headersFromText(headers), ...(contentType.trim() && { 'content-type': contentType.trim() }) },
        body,
        delay_ms: duration(delay),
      })),
    }),
  },
  web_socket_script: {
    label: 'WebSocket',
    traffic: 'websocket',
    blank: { opcode: 1, payload: 'hello', delay: '0' },
    read: rule => (rule.behavior.frames || []).map(({ opcode, payload, delay_ms }) => ({ opcode, payload, delay: String(delay_ms || 0) })),
    write: steps => ({
      behavior: { type: 'web_socket_script', frames: steps.map(({ opcode, payload, delay }) => ({ opcode, payload, delay_ms: duration(delay) })) },
    }),
  },
  grpc_script: {
    label: 'gRPC',
    traffic: 'grpc',
    blank: { base64: true, payload: '', compressed: false, delay: '0' },
    read: rule => (rule.behavior.messages || []).map(({ payload_base64, compressed, delay_ms }) => {
      const text = textFromBase64(payload_base64);
      return { base64: text === null, payload: text ?? payload_base64, compressed, delay: String(delay_ms || 0) };
    }),
    write: (steps, { trailers }) => ({
      behavior: {
        type: 'grpc_script',
        messages: steps.map(({ base64, payload, compressed, delay }) => ({
          payload_base64: base64 ? payload.replace(/\s+/g, '') : base64FromText(payload),
          compressed,
          delay_ms: duration(delay),
        })),
        trailers: headersFromText(trailers),
      },
    }),
  },
  tunnel_decision: {
    label: 'Tunnel',
    traffic: 'tunnel',
    blank: { allow: false, delay: '0' },
    read: rule => [{ allow: rule.behavior.decision.allow, delay: String(rule.behavior.decision.delay_ms || 0) }],
    write: ([{ allow, delay }]) => ({
      behavior: { type: 'tunnel_decision', decision: { allow, delay_ms: duration(delay) } },
    }),
  },
};

const mockType = rule => rule?.behavior?.type || 'http_response';

// ─── Fields ────────────────────────────────────────────────────────────

/** What a mock sends, one card for each reply, frame or message. */
function Steps({ noun, steps, blank, onChange, least = 1, children }) {
  const change = (index, part) => onChange(steps.map((step, i) => i === index ? { ...step, ...part } : step));
  return <>
    {steps.map((step, index) => (
      <section className="mock-step" key={index} aria-label={`${noun} ${index + 1}`}>
        <header>
          <b>{noun} {index + 1}</b>
          <label>Delay <input className="cmp-input" type="number" min="0" value={step.delay} onChange={e => change(index, { delay: e.target.value })} aria-label="Delay in milliseconds" /> ms</label>
          {steps.length > least && <button type="button" className="copy-btn" onClick={() => onChange(steps.filter((_, i) => i !== index))} aria-label={`Remove ${noun.toLowerCase()} ${index + 1}`}>×</button>}
        </header>
        {children(step, part => change(index, part))}
      </section>
    ))}
    <button type="button" className="btn ghost" onClick={() => onChange([...steps, blank])}>+ Add {noun.toLowerCase()}</button>
  </>;
}

const MOCK_PRESETS = [
  { label: 'Empty 200', status: '200', body: '{}' },
  { label: '404 Not Found', status: '404', body: '{"error":"not found"}' },
  { label: '500 Error', status: '500', body: '{"error":"internal server error"}' },
  { label: '401 Unauth', status: '401', body: '{"error":"unauthorized"}' },
  { label: '429 Rate limit', status: '429', body: '{"error":"rate limit exceeded"}', delay: '500' },
];

const textareaStyle = { resize: 'vertical', fontFamily: 'var(--font-mono)', fontSize: 12, width: '100%' };

function HttpReply({ step, onChange, captures }) {
  const looksLikeJson = step.contentType.toLowerCase().includes('json') && step.body;
  let jsonError = null;
  if (looksLikeJson) {
    try { JSON.parse(step.body); } catch (error) { jsonError = error.message; }
  }
  return <>
    <Field label="Status"><input className="cmp-input" type="number" min="200" max="599" value={step.status} onChange={e => onChange({ status: e.target.value })} aria-label="Status code" /></Field>
    <Field label="Content-Type"><input className="cmp-input" value={step.contentType} onChange={e => onChange({ contentType: e.target.value })} placeholder="none" aria-label="Content-Type" /></Field>
    <Field label="Other headers"><textarea className="cmp-input" rows={2} value={step.headers} onChange={e => onChange({ headers: e.target.value })} placeholder="Name: value" style={{ ...textareaStyle, minHeight: 0 }} /></Field>
    <Field label="Body"><textarea className={'cmp-input' + (jsonError ? ' invalid' : '')} rows={5} value={step.body} onChange={e => onChange({ body: e.target.value })} style={textareaStyle} /></Field>
    {captures && <div className="mock-note"><code>{'${1}'}</code> stands for the first group of the path pattern.</div>}
    {looksLikeJson && (
      <div className="mock-note">
        {jsonError
          ? <span style={{ color: 'var(--c-5xx)' }}>{jsonError}</span>
          : <button type="button" className="copy-btn" onClick={() => onChange({ body: JSON.stringify(JSON.parse(step.body), null, 2) })}>Prettify</button>}
      </div>
    )}
  </>;
}

const OPCODES = [[1, 'Text'], [2, 'Binary'], [8, 'Close'], [9, 'Ping'], [10, 'Pong']];

function WsFrame({ step, onChange }) {
  return <>
    <Field label="Type">
      <select className="cmp-input" value={step.opcode} onChange={e => onChange({ opcode: Number(e.target.value) })} aria-label="Frame type">
        {OPCODES.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
      </select>
    </Field>
    <Field label="Payload"><textarea className="cmp-input" rows={3} value={step.payload} onChange={e => onChange({ payload: e.target.value })} style={textareaStyle} /></Field>
  </>;
}

function GrpcMessage({ step, onChange }) {
  return <>
    <Field label="Payload as">
      <select className="cmp-input" value={step.base64 ? 'base64' : 'text'} onChange={e => onChange({ base64: e.target.value === 'base64' })} aria-label="Payload as">
        <option value="base64">Base64</option><option value="text">Text</option>
      </select>
    </Field>
    <Field label="Payload"><textarea className="cmp-input" rows={3} value={step.payload} onChange={e => onChange({ payload: e.target.value })} placeholder={step.base64 ? 'The Protobuf message, such as CgVoZWxsbw==' : ''} style={textareaStyle} /></Field>
    <Field label="Compressed"><Toggle on={step.compressed} onChange={compressed => onChange({ compressed })} label="Mark the message as compressed" /></Field>
  </>;
}

// ─── Dialog ────────────────────────────────────────────────────────────

function MockModal({ rule, onClose, onSave }) {
  const [name, setName] = React.useState(rule?.name || '');
  const [loc, setLoc] = React.useState(rule?.location || EMPTY_MOCK_LOC);
  const [type, setType] = React.useState(mockType(rule));
  const [trailers, setTrailers] = React.useState(headersToText(rule?.behavior?.trailers));
  // Kept for every kind, so that a look at another one loses nothing.
  const [stepsOf, setStepsOf] = React.useState(() => Object.fromEntries(Object.entries(MOCK_KINDS).map(([key, kind]) => {
    const steps = rule && key === mockType(rule) ? kind.read(rule) : [];
    return [key, steps.length || (rule?.behavior && key === mockType(rule)) ? steps : [kind.blank]];
  })));
  const kind = MOCK_KINDS[type];
  const steps = stepsOf[type];
  const setSteps = next => setStepsOf(all => ({ ...all, [type]: next }));

  const selectType = (next) => {
    setType(next);
    setLoc(loc => applyTrafficKind(loc, MOCK_KINDS[next].traffic));
  };
  const save = async () => {
    try {
      await onSave({ name, location: loc, responses: [], ...kind.write(steps, { trailers }) });
    } catch (error) {
      notifyError(error.message || error);
    }
  };

  return (
    <Modal title={rule?.id ? `Edit — ${rule.name}` : 'Add mock'} onClose={onClose} onSave={save}>
      <div style={{ display: 'flex', gap: 8, alignItems: 'center', marginBottom: 8 }}>
        <input className="cmp-input" style={{ flex: 1 }} value={name} onChange={e => setName(e.target.value)}
               placeholder="Name (optional)" aria-label="Name" autoFocus />
        <select className="cmp-input" style={{ width: 132 }} value={type} onChange={e => selectType(e.target.value)} aria-label="Kind of mock">
          {Object.entries(MOCK_KINDS).map(([value, { label }]) => <option key={value} value={value}>{label}</option>)}
        </select>
      </div>
      <LocationEditor loc={loc} onChange={setLoc} />
      {type === 'http_response' && <>
        {!rule?.id && (
          <div className="mock-presets">
            <span>Start from</span>
            {MOCK_PRESETS.map(({ label, ...preset }) => (
              <button key={label} type="button" className="copy-btn" onClick={() => setSteps([{ ...kind.blank, ...preset }])}>{label}</button>
            ))}
          </div>
        )}
        {steps.length > 1 && <p className="mock-note">Each request gets the next reply, then they start over.</p>}
        <Steps noun="Reply" steps={steps} blank={kind.blank} onChange={setSteps}>{(step, onChange) => <HttpReply step={step} onChange={onChange} captures={loc.mode === 'regex'} />}</Steps>
      </>}
      {type === 'web_socket_script' && (
        <Steps noun="Frame" steps={steps} blank={kind.blank} onChange={setSteps} least={0}>{(step, onChange) => <WsFrame step={step} onChange={onChange} />}</Steps>
      )}
      {type === 'grpc_script' && <>
        <Steps noun="Message" steps={steps} blank={kind.blank} onChange={setSteps} least={0}>{(step, onChange) => <GrpcMessage step={step} onChange={onChange} />}</Steps>
        <Field label="Trailers"><textarea className="cmp-input" rows={3} value={trailers} onChange={e => setTrailers(e.target.value)} placeholder={'grpc-status: 5\ngrpc-message: not found'} style={{ ...textareaStyle, marginTop: 10 }} /></Field>
      </>}
      {type === 'tunnel_decision' && <>
        <Field label="Decision">
          <select className="cmp-input" value={steps[0].allow ? 'allow' : 'deny'} onChange={e => setSteps([{ ...steps[0], allow: e.target.value === 'allow' }])}>
            <option value="deny">Deny</option><option value="allow">Allow</option>
          </select>
        </Field>
        <Field label="Delay in ms"><input className="cmp-input" type="number" min="0" value={steps[0].delay} onChange={e => setSteps([{ ...steps[0], delay: e.target.value }])} /></Field>
      </>}
    </Modal>
  );
}

Object.assign(window, { MockModal, EMPTY_MOCK_LOC, mockType, textFromBase64 });
