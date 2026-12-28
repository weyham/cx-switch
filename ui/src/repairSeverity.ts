export interface SeverityInput {
  lineageBreaksCount: number;
  providerMismatch: string | null;
  modelMismatch: string | null;
  cwdExists: boolean | null;
  staleRootsCount: number;
  oversizedImages: number;
  hasComplexCheckpoint: boolean;
  isParentOfOthers: boolean;
}

export type RowSeverity = "critical" | "warning" | null;

export function taskSeverity(input: SeverityInput): RowSeverity {
  if (
    input.lineageBreaksCount > 0 ||
    input.providerMismatch != null ||
    (input.providerMismatch == null && input.modelMismatch != null) ||
    input.cwdExists === false
  ) {
    return "critical";
  }
  if (
    input.staleRootsCount > 0 ||
    input.oversizedImages > 0 ||
    input.hasComplexCheckpoint ||
    input.isParentOfOthers
  ) {
    return "warning";
  }
  return null;
}
