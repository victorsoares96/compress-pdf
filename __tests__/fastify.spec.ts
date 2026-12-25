import http from 'node:http';
import Fastify, { type FastifyInstance } from 'fastify';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import compress from '@/compress';
import { compressPdf } from '../src/fastify';

vi.mock('@/compress', () => ({
  default: vi.fn(),
}));

const compressMock = vi.mocked(compress);
const PDF = Buffer.from('%PDF-in');
const OUT = Buffer.from('%PDF-out');

let app: FastifyInstance;

/** A real server: `inject` hides errors that only a running one has. */
async function start(): Promise<string> {
  return app.listen({ port: 0, host: '127.0.0.1' });
}

function post(url: string, body: Buffer, type = 'application/pdf') {
  return fetch(url, {
    method: 'POST',
    headers: { 'content-type': type },
    body: new Uint8Array(body),
  });
}

describe('fastify adapter on a real server', () => {
  beforeEach(() => {
    app = Fastify();
    compressMock.mockReset();
    compressMock.mockImplementation(
      async () =>
        Object.assign(Buffer.from(OUT), {
          originalSize: 20,
          compressedSize: OUT.length,
          compressionRatio: 0.4,
          duration: 1,
        }) as never
    );
  });

  afterEach(async () => {
    await app.close();
  });

  it('compresses an upload, more than once', async () => {
    app.post('/compress', compressPdf({ resolution: 'screen' }));
    const url = `${await start()}/compress`;

    const first = await post(url, PDF);
    const second = await post(url, PDF, 'Application/PDF; charset=binary');

    expect([first.status, second.status]).toEqual([200, 200]);
    expect(first.headers.get('content-type')).toBe('application/pdf');
    expect(first.headers.get('x-original-size')).toBe('20');
    expect(Buffer.from(await first.arrayBuffer())).toEqual(OUT);
    expect(compressMock).toHaveBeenCalledTimes(2);
    expect(compressMock).toHaveBeenCalledWith(
      PDF,
      expect.objectContaining({ resolution: 'screen' })
    );
  });

  it('works inside a plugin and leaves other routes alone', async () => {
    app.post('/other', async () => 'other');
    app.register(async (scope) => {
      scope.post('/compress', compressPdf());
    });
    const url = await start();

    expect((await post(`${url}/compress`, PDF)).status).toBe(200);
    expect((await post(`${url}/other`, PDF)).status).toBe(415);
  });

  it('uses the PDF parser of the app when there is one', async () => {
    const parser = vi.fn(
      (_request: unknown, body: Buffer, done: (e: null, b: Buffer) => void) =>
        done(null, body)
    );
    app.addContentTypeParser(
      'application/pdf',
      { parseAs: 'buffer' },
      parser as never
    );
    app.post('/compress', compressPdf());

    expect((await post(`${await start()}/compress`, PDF)).status).toBe(200);
    expect(parser).toHaveBeenCalledOnce();
  });

  it('answers 413 past the limit of the route or of the app', async () => {
    await app.close();
    app = Fastify({ bodyLimit: 10 });
    app.post('/app', compressPdf());
    app.post('/route', compressPdf({ bodyLimit: 4 }));
    app.post('/larger', compressPdf({ bodyLimit: 100 }));
    const url = await start();

    expect((await post(`${url}/app`, Buffer.alloc(11))).status).toBe(413);
    expect((await post(`${url}/app`, Buffer.alloc(10))).status).toBe(200);
    expect((await post(`${url}/route`, PDF)).status).toBe(413);
    expect((await post(`${url}/larger`, Buffer.alloc(50))).status).toBe(200);
    expect(compressMock).toHaveBeenCalledTimes(2);
  });

  it('answers 413 when an upload without a length passes the limit', async () => {
    app.post('/compress', compressPdf({ bodyLimit: 4 }));
    const url = `${await start()}/compress`;

    const status = await new Promise<number | undefined>((resolve, reject) => {
      const request = http.request(
        url,
        { method: 'POST', headers: { 'content-type': 'application/pdf' } },
        (response) => {
          response.resume();
          resolve(response.statusCode);
        }
      );
      request.on('error', reject);
      request.write('abc');
      request.write('def');
      request.end();
    });

    expect(status).toBe(413);
    expect(compressMock).not.toHaveBeenCalled();
  });

  it('answers 400 to an empty body and 415 to another type', async () => {
    app.post('/compress', compressPdf());
    const url = `${await start()}/compress`;

    expect((await post(url, Buffer.alloc(0))).status).toBe(400);
    expect((await post(url, PDF, 'application/zip')).status).toBe(415);
    expect(compressMock).not.toHaveBeenCalled();
  });

  it('does not read the body when a hook of the app refuses the request', async () => {
    app.addHook('onRequest', async (_request, reply) => {
      await reply.code(401).send('no');
    });
    app.post('/compress', compressPdf());

    expect((await post(`${await start()}/compress`, PDF)).status).toBe(401);
    expect(compressMock).not.toHaveBeenCalled();
  });

  it('gives later hooks the body and the headers of the request', async () => {
    const seen = vi.fn();
    app.addHook('preHandler', async (request) => {
      seen(
        request.body,
        request.headers['content-type'],
        request.headers['content-length']
      );
    });
    app.post('/compress', compressPdf());
    await post(`${await start()}/compress`, PDF);

    expect(seen).toHaveBeenCalledWith(
      PDF,
      'application/pdf',
      String(PDF.length)
    );
  });

  it('keeps working when the route replaces the hooks it does not need', async () => {
    app.post('/compress', {
      ...compressPdf(),
      onRequest: async () => {},
      preValidation: async () => {},
    });

    expect((await post(`${await start()}/compress`, PDF)).status).toBe(200);
  });

  it('aborts the work when the client goes away', async () => {
    let aborted: () => void = () => {};
    const done = new Promise<void>((resolve) => {
      aborted = resolve;
    });
    const client = new AbortController();
    compressMock.mockImplementation(
      (_file, options) =>
        new Promise((_resolve, reject) => {
          options?.signal?.addEventListener('abort', () => {
            aborted();
            reject(new Error('aborted'));
          });
          client.abort();
        }) as never
    );
    app.post('/compress', compressPdf());

    await expect(
      fetch(`${await start()}/compress`, {
        method: 'POST',
        headers: { 'content-type': 'application/pdf' },
        body: new Uint8Array(PDF),
        signal: client.signal,
      })
    ).rejects.toThrow();
    await done;
  });
});
