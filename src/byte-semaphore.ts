function abortError(signal?: AbortSignal): Error {
  const reason: unknown = signal?.reason;
  if (reason instanceof Error) return reason;
  const error = new Error('The operation was aborted.');
  error.name = 'AbortError';
  return error;
}

/**
 * Caps how many bytes of work run at once. Each holder asks for an amount;
 * callers wait in FIFO order until it fits. A request larger than the whole
 * capacity runs alone instead of waiting forever.
 */
export class ByteSemaphore {
  private used = 0;

  private readonly waiting: Array<{
    bytes: number;
    grant: () => void;
  }> = [];

  constructor(readonly capacity: number) {
    if (!Number.isFinite(capacity) || capacity <= 0) {
      throw new RangeError(
        `capacity must be a positive number, got ${capacity}`
      );
    }
  }

  /** Bytes currently held. */
  get inUse(): number {
    return this.used;
  }

  /** Requests still waiting. */
  get pending(): number {
    return this.waiting.length;
  }

  /**
   * Wait until `bytes` fit, then hold them. Resolves to a release function
   * that must be called exactly once. Rejects if `signal` aborts first.
   */
  acquire(bytes: number, signal?: AbortSignal): Promise<() => void> {
    const amount = Math.min(Math.max(0, bytes), this.capacity);
    if (signal?.aborted) {
      return Promise.reject(abortError(signal));
    }
    if (this.waiting.length === 0 && this.used + amount <= this.capacity) {
      this.used += amount;
      return Promise.resolve(this.releaser(amount));
    }

    return new Promise((resolve, reject) => {
      const entry = { bytes: amount, grant: (): void => {} };
      const onAbort = (): void => {
        const index = this.waiting.indexOf(entry);
        if (index >= 0) {
          this.waiting.splice(index, 1);
          // A removed head may let the next request run.
          this.drain();
        }
        reject(abortError(signal));
      };
      entry.grant = () => {
        signal?.removeEventListener('abort', onAbort);
        this.used += amount;
        resolve(this.releaser(amount));
      };
      signal?.addEventListener('abort', onAbort, { once: true });
      this.waiting.push(entry);
    });
  }

  private releaser(amount: number): () => void {
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.used -= amount;
      this.drain();
    };
  }

  private drain(): void {
    while (this.waiting.length > 0) {
      const next = this.waiting[0];
      // FIFO: a big request at the head is not overtaken by smaller ones.
      if (this.used > 0 && this.used + next.bytes > this.capacity) return;
      this.waiting.shift();
      next.grant();
    }
  }
}
