export type Failure = {
  version: 1;
  status: "error";
  code: "invalid_request" | "unsupported_version" | "unsupported" | "too_large"
    | "invalid_sql" | "internal" | "cancelled" | "deadline";
};
export type Response<T> = Failure | { version: 1; status: "ok" | "partial"; report: T };
export type Analysis = {
  complexity: {
    score: number;
    band: string;
    metrics: Record<string, number> & { joins: number; ctes: number; lines: number };
  };
};
export class Kumo {
  private constructor();
  static init(): Promise<Kumo>;
  capabilities(): Response<{ operations: string[]; max_bytes: number }>;
  analyze(sql: string): Response<Analysis>;
  format(sql: string): Response<{ sql: string; changed: boolean }>;
  request(input: {version: number; operation: {op: string; [key: string]: unknown}}): Response<Record<string, unknown>>;
}
