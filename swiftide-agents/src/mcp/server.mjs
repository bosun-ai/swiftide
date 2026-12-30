// Independent server for the opt-in Rust interoperability tests.
import { createMcpHandler, McpServer, ResourceTemplate } from '@modelcontextprotocol/server';
import { serveStdio, StdioServerTransport } from '@modelcontextprotocol/server/stdio';
import { toNodeHandler } from '@modelcontextprotocol/node';
import { createServer } from 'node:http';
import { z } from 'zod';

function buildServer() {
    const server = new McpServer({ name: 'ledger', version: '1' });
    server.registerTool('invoice.total', {
        inputSchema: z.object({ units: z.number(), price: z.number() }),
        outputSchema: z.object({ total: z.number() }),
    }, ({ units, price }) => ({
        content: [{ type: 'text', text: 'Invoice calculated' }],
        structuredContent: { total: units * price },
    }));
    server.registerTool('hidden', {}, () => ({ content: [] }));
    server.registerResource('terms', 'ledger://terms', {}, uri => ({
        contents: [{ uri: uri.href, text: 'Net 30' }],
    }));
    server.registerResource('invoice', new ResourceTemplate('ledger://invoice/{id}', {
        list: undefined,
    }), {}, (uri, { id }) => ({
        contents: [{ uri: uri.href, text: 'Invoice ' + id }],
    }));
    server.registerPrompt('review', { argsSchema: z.object({ id: z.string() }) }, ({ id }) => ({
        messages: [{ role: 'user', content: { type: 'text', text: 'Review invoice ' + id } }],
    }));
    return server;
}

if (process.argv[1] === 'http') {
    const http = createServer(toNodeHandler(createMcpHandler(buildServer, { legacy: "reject" })));
    http.listen(0, '127.0.0.1', () => console.log('http://127.0.0.1:' + http.address().port));
} else if (process.argv[1] === "legacy") {
    await buildServer().connect(new StdioServerTransport());
} else {
    serveStdio(buildServer, { legacy: "reject" });
}
