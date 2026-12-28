import { buffer } from 'node:stream/consumers';

const body = await buffer(process.stdin);
const reply = await fetch(process.argv[2], { method: 'POST', body });
process.stdout.write(Buffer.from(await reply.arrayBuffer()));
