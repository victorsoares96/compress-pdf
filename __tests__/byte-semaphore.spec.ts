import { describe, expect, it } from 'vitest';
import { ByteSemaphore } from '../src/byte-semaphore';

const tick = (): Promise<void> =>
  new Promise((r) => {
    setImmediate(r);
  });

describe('ByteSemaphore', () => {
  it('grants at once while the capacity allows', async () => {
    const sem = new ByteSemaphore(100);
    const a = await sem.acquire(40);
    const b = await sem.acquire(60);
    expect(sem.inUse).toBe(100);
    a();
    b();
    expect(sem.inUse).toBe(0);
  });

  it('makes a request wait until enough bytes are released', async () => {
    const sem = new ByteSemaphore(100);
    const first = await sem.acquire(80);
    let granted = false;
    const second = sem.acquire(50).then((release) => {
      granted = true;
      return release;
    });
    await tick();
    expect(granted).toBe(false);
    expect(sem.pending).toBe(1);

    first();
    (await second)();
    expect(granted).toBe(true);
    expect(sem.inUse).toBe(0);
  });

  it('keeps FIFO order: a small request does not overtake a big one', async () => {
    const sem = new ByteSemaphore(100);
    const holder = await sem.acquire(60);
    const order: string[] = [];
    const big = sem.acquire(80).then((r) => {
      order.push('big');
      return r;
    });
    const small = sem.acquire(10).then((r) => {
      order.push('small');
      return r;
    });
    await tick();
    expect(order).toEqual([]);

    holder();
    (await big)();
    (await small)();
    expect(order).toEqual(['big', 'small']);
  });

  it('runs a request bigger than the capacity alone instead of forever waiting', async () => {
    const sem = new ByteSemaphore(100);
    const release = await sem.acquire(1_000);
    expect(sem.inUse).toBe(100);
    release();
    expect(sem.inUse).toBe(0);
  });

  it('ignores a second call to the same release function', async () => {
    const sem = new ByteSemaphore(100);
    const release = await sem.acquire(50);
    release();
    release();
    expect(sem.inUse).toBe(0);
  });

  it('rejects at once when the signal is already aborted', async () => {
    const sem = new ByteSemaphore(100);
    const controller = new AbortController();
    controller.abort();
    await expect(sem.acquire(10, controller.signal)).rejects.toThrow();
    expect(sem.inUse).toBe(0);
  });

  it('drops a waiting request on abort and lets the next one run', async () => {
    const sem = new ByteSemaphore(100);
    const holder = await sem.acquire(90);
    const controller = new AbortController();
    const aborted = sem.acquire(50, controller.signal);
    const next = sem.acquire(5);

    controller.abort();
    await expect(aborted).rejects.toThrow();
    // 90 + 5 fits once the aborted head is gone.
    (await next)();
    holder();
    expect(sem.pending).toBe(0);
    expect(sem.inUse).toBe(0);
  });

  it('rejects a capacity that is not positive', () => {
    expect(() => new ByteSemaphore(0)).toThrow(RangeError);
    expect(() => new ByteSemaphore(Number.NaN)).toThrow(RangeError);
  });
});
