import type { Readable } from 'node:stream';
import type { UploadOptions } from './types';
import {
  compressUpload,
  positiveLimit,
  trackClose,
  type CloseSource,
} from './http-compress';

const PDF_TYPE = 'application/pdf';
const FASTIFY_DEFAULT_BODY_LIMIT = 1024 * 1024;
const BODY_HEADERS = ['content-type', 'content-length', 'transfer-encoding'];

type Headers = Record<string, string | string[] | undefined>;

type FastifyApp = {
  initialConfig?: { bodyLimit?: number };
  hasContentTypeParser(contentType: string): boolean;
};

type FastifyRequest = {
  body?: unknown;
  routeOptions?: { bodyLimit?: number };
  headers: Headers;
};

type FastifyReply = {
  code(status: number): unknown;
  header(name: string, value: string | number): unknown;
  send(body: Buffer | string): unknown;
  raw: CloseSource;
};

type Upload = { body: Buffer; headers: Headers };

function tooLarge(): Error {
  return Object.assign(new Error('the request body is larger than the limit'), {
    statusCode: 413,
  });
}

function isPdf(headers: Headers): boolean {
  const type = String(headers['content-type'] ?? '');
  return type.split(';')[0].trim().toLowerCase() === PDF_TYPE;
}

function payloadLimit(app: FastifyApp, request: FastifyRequest): number {
  const routeLimit = request.routeOptions?.bodyLimit;
  if (positiveLimit(routeLimit)) return routeLimit;
  const configured = app.initialConfig?.bodyLimit;
  if (positiveLimit(configured)) return configured;
  return FASTIFY_DEFAULT_BODY_LIMIT;
}

async function readPayload(payload: Readable, limit: number): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    let size = 0;
    const onData = (chunk: Buffer): void => {
      size += chunk.length;
      if (size <= limit) {
        chunks.push(chunk);
        return;
      }
      // Paused, not destroyed: the 413 needs the connection.
      payload.off('data', onData);
      payload.pause();
      reject(tooLarge());
    };
    payload.on('data', onData);
    payload.once('end', () => resolve(Buffer.concat(chunks)));
    // Kept until the end: an error without a listener would stop the process.
    payload.on('error', reject);
    payload.once('close', () =>
      reject(new Error('the request was closed too early'))
    );
  });
}

function send(
  reply: FastifyReply,
  status: number,
  contentType: string,
  headers: Record<string, string>,
  body: Buffer | string
): void {
  reply.code(status);
  reply.header('Content-Type', contentType);
  Object.entries(headers).forEach(([name, value]) => {
    reply.header(name, value);
  });
  reply.send(body);
}

/**
 * Fastify route options for `app.post('/compress', compressPdf())`.
 * The route reads an `application/pdf` body itself, unless the app has a
 * parser for it. Pass `bodyLimit` here or on the route. Otherwise the Fastify
 * instance limit is used.
 */
export function compressPdf(options?: UploadOptions) {
  const uploads = new WeakMap<object, Upload>();

  /**
   * Fastify takes no new parsers once it is running, and a route cannot reach
   * the app before that. So the body is read here, and Fastify is told that
   * there is none: it would answer 415 to a type without a parser.
   */
  async function preParsing(
    this: FastifyApp,
    request: FastifyRequest,
    reply: FastifyReply,
    payload: Readable
  ): Promise<void> {
    if (!isPdf(request.headers) || this.hasContentTypeParser(PDF_TYPE)) return;
    const limit = payloadLimit(this, request);
    try {
      if (Number(request.headers['content-length']) > limit) throw tooLarge();
      const body = await readPayload(payload, limit);
      const headers: Headers = {};
      BODY_HEADERS.forEach((name) => {
        if (request.headers[name] === undefined) return;
        headers[name] = request.headers[name];
        delete request.headers[name];
      });
      uploads.set(request, { body, headers });
    } catch (error) {
      // The rest of the body is not read, so the connection cannot be reused.
      reply.header('Connection', 'close');
      throw error;
    }
  }

  /** Give the hooks that follow the request as it came. */
  async function preValidation(request: FastifyRequest): Promise<void> {
    const upload = uploads.get(request);
    if (!upload) return;
    Object.assign(request.headers, upload.headers);
    request.body = upload.body;
  }

  async function handler(
    request: FastifyRequest,
    reply: FastifyReply
  ): Promise<void> {
    const response = trackClose(reply.raw);
    if (response.closed()) return;
    const body = uploads.get(request)?.body ?? request.body;
    const result = await compressUpload(body, options, response.signal);
    response.settle();
    if (response.closed()) return;
    send(reply, result.status, result.contentType, result.headers, result.body);
  }

  const bodyLimit = options?.bodyLimit;
  return {
    ...(positiveLimit(bodyLimit) ? { bodyLimit } : {}),
    preParsing,
    preValidation,
    handler,
  };
}
