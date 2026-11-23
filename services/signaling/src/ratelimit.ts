/** Limitador de tentativas de senha por IP usando janela deslizante. */
export class PasswordRateLimiter {
  private readonly attempts = new Map<string, number[]>();

  constructor(
    private readonly maxAttempts = 5,
    private readonly windowMs = 60_000,
  ) {}

  isBlocked(ip: string, now = Date.now()): boolean {
    const list = this.prune(ip, now);
    return list.length >= this.maxAttempts;
  }

  recordFailure(ip: string, now = Date.now()): boolean {
    const list = this.prune(ip, now);
    list.push(now);
    this.attempts.set(ip, list);
    return list.length >= this.maxAttempts;
  }

  clear(ip: string): void {
    this.attempts.delete(ip);
  }

  private prune(ip: string, now: number): number[] {
    const cutoff = now - this.windowMs;
    const list = (this.attempts.get(ip) ?? []).filter((t) => t > cutoff);
    if (list.length === 0) {
      this.attempts.delete(ip);
    } else {
      this.attempts.set(ip, list);
    }
    return list;
  }
}
