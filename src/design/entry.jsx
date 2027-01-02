import React from 'react';
import { createRoot } from 'react-dom/client';
import './styles.css';

await import('./tweaks-panel.jsx');
await import('./json.jsx');
await import('./redaction.jsx');
await import('./server.jsx');
await import('./commands.jsx');
await import('./icons.jsx');
await import('./context-menu.jsx');
await import('./sessions-table.jsx');
await import('./detail-panel.jsx');
await import('./surfaces.jsx');
await import('./mock-dialog.jsx');
await import('./surfaces-extra.jsx');
await import('./session-dialogs.jsx');
await import('./compose.jsx');
await import('./assistant.jsx');
await import('./app.jsx');

createRoot(document.getElementById('root')).render(<window.App />);
