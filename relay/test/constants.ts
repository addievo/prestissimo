/**
 * Test values only, shared by vitest.config.ts (bindings) and the tests. Real values are Worker
 * secrets generated on the user's PC; they never appear in this repository.
 */
export const TEST_RELAY_SECRET = "test-relay-secret-0123456789abcdefghijklmnopqrstuv";
export const TEST_APPROVAL_CODE = "ABCD-EFGH-JKMN-PQRS";
/** The PC answer timeout the tests run with (the real one is 15 s). */
export const TEST_RPC_TIMEOUT_MS = 1000;
