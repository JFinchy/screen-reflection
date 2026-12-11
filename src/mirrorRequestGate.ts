/**
 * Tracks the explicit mirror request which currently owns UI, channel, and ACK
 * side effects. Native-to-JPEG fallback deliberately keeps the same identity;
 * only an explicit replacement or a matching terminal event changes the gate.
 */
export class MirrorRequestGate {
  #currentRequestId: string | null = null;

  replace(requestId: string): string | null {
    const previous = this.#currentRequestId;
    this.#currentRequestId = requestId;
    return previous;
  }

  current(): string | null {
    return this.#currentRequestId;
  }

  isCurrent(requestId: string): boolean {
    return this.#currentRequestId === requestId;
  }

  clear(requestId: string): boolean {
    if (!this.isCurrent(requestId)) return false;
    this.#currentRequestId = null;
    return true;
  }

  /**
   * A bare stopped event has no identity and therefore cannot safely clear
   * whatever explicit request happens to be current when it is delivered.
   */
  matchesStopped(requestId: string | null): boolean {
    return requestId !== null && this.isCurrent(requestId);
  }
}
