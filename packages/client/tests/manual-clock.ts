import type { Clock } from "../src/index.ts";

/** Deterministic fake clock shared by unit tests and the protocol fixture runner. */
export class ManualClock implements Clock {
	private currentMs: number;
	private nextHandle = 1;
	private readonly timers = new Map<
		number,
		{ atMs: number; callback: () => void }
	>();

	constructor(initialMs = 0) {
		this.currentMs = initialMs;
	}

	now(): number {
		return this.currentMs;
	}

	setTimeout(callback: () => void, delayMs: number): () => void {
		const handle = this.nextHandle++;
		this.timers.set(handle, {
			atMs: this.currentMs + Math.max(0, delayMs),
			callback,
		});
		return () => {
			this.timers.delete(handle);
		};
	}

	/** Fires the earliest scheduled timer, advancing `now()` to its deadline. */
	fireNextTimer(): boolean {
		const earliest = this.earliestTimer();
		if (earliest === undefined) {
			return false;
		}
		this.timers.delete(earliest.handle);
		this.currentMs = earliest.atMs;
		earliest.callback();
		return true;
	}

	/**
	 * Fires the earliest scheduled timer early (at `deadline - earlyByMs`),
	 * simulating timer jitter or clock coalescing.
	 */
	fireNextTimerEarly(earlyByMs: number): boolean {
		const earliest = this.earliestTimer();
		if (earliest === undefined) {
			return false;
		}
		this.timers.delete(earliest.handle);
		this.currentMs = Math.max(this.currentMs, earliest.atMs - earlyByMs);
		earliest.callback();
		return true;
	}

	/** Advances `now()` by `ms`, firing any timers whose deadline falls on or before the target. */
	advanceBy(ms: number): void {
		const target = this.currentMs + ms;
		while (true) {
			const earliest = this.earliestTimer(target);
			if (earliest === undefined) {
				break;
			}
			this.timers.delete(earliest.handle);
			this.currentMs = earliest.atMs;
			earliest.callback();
		}
		this.currentMs = target;
	}

	private earliestTimer(
		maxAtMs = Number.POSITIVE_INFINITY,
	): { handle: number; atMs: number; callback: () => void } | undefined {
		let best:
			| { handle: number; atMs: number; callback: () => void }
			| undefined;
		for (const [handle, timer] of this.timers) {
			if (
				timer.atMs <= maxAtMs &&
				(best === undefined || timer.atMs < best.atMs)
			) {
				best = { handle, atMs: timer.atMs, callback: timer.callback };
			}
		}
		return best;
	}
}
