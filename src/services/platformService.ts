import { request as invoke } from '../utils/request';
import { Platform, ApiKey, Model, ModelUsageEntry } from '../types/platform';

// ============================================================================
// Platform
// ============================================================================

export async function listPlatforms(): Promise<Platform[]> {
  return await invoke('list_platforms');
}

export async function addPlatform(name: string, baseUrl: string, pathPrefix: string, notes?: string, modelPaths?: string[]): Promise<Platform> {
  return await invoke('add_platform', { name, baseUrl, pathPrefix, notes, modelPaths });
}

export async function updatePlatform(
  platformId: string,
  name?: string,
  baseUrl?: string,
  pathPrefix?: string,
  notes?: string,
  modelPaths?: string[]
): Promise<Platform> {
  return await invoke('update_platform', { platformId, name, baseUrl, pathPrefix, notes, modelPaths });
}

export function getUpstreamUsage(platformId: string, keyId: string): Promise<unknown> {
  return invoke('get_upstream_usage', { platformId, keyId });
}

export async function deletePlatform(platformId: string): Promise<void> {
  return await invoke('delete_platform', { platformId });
}

// ============================================================================
// Model
// ============================================================================

export async function listModels(platformId: string): Promise<Model[]> {
  return await invoke('list_models', { platformId });
}

export async function addModel(
  platformId: string,
  modelName: string,
  displayName: string,
  perDay?: number,
  perMonth?: number,
  maxInputTokens?: number | null,
  maxOutputTokens?: number | null,
): Promise<Model> {
  return await invoke('add_model', { platformId, modelName, displayName, perDay, perMonth, maxInputTokens, maxOutputTokens });
}

export async function updateModel(
  modelId: string,
  modelName?: string,
  displayName?: string,
  perDay?: number,
  perMonth?: number,
  maxInputTokens?: number | null,
  maxOutputTokens?: number | null,
): Promise<Model> {
  return await invoke('update_model', { modelId, modelName, displayName, perDay, perMonth, maxInputTokens, maxOutputTokens });
}

export async function deleteModel(modelId: string): Promise<void> {
  return await invoke('delete_model', { modelId });
}

export interface RefreshModelsResult {
  updated: string[];
  created: string[];
  total_upstream: number;
  total_local_before: number;
  message: string;
}

export interface UpstreamModelInfo {
  source_path: string | null;
  model_name: string;
  display_name: string;
  max_input_tokens?: number | null;
  max_output_tokens?: number | null;
  already_imported: boolean;
}

export interface ImportModelsResult {
  imported: string[];
  skipped: string[];
  message: string;
}

export interface TestModelResult {
  success: boolean;
  latency_ms: number;
  model_name: string;
  message: string;
}

/** Fetch model info from the upstream API and update local model config. */
export async function refreshModelsFromUpstream(platformId: string): Promise<RefreshModelsResult> {
  return await invoke('refresh_models_from_upstream', { platformId });
}

/** List upstream models WITHOUT importing them (each marked already_imported). */
export async function listUpstreamModels(platformId: string): Promise<UpstreamModelInfo[]> {
  return await invoke('list_upstream_models', { platformId });
}

/** Import only the selected model names from the upstream list. */
export async function importModels(platformId: string, modelNames: string[]): Promise<ImportModelsResult> {
  return await invoke('import_models', { platformId, modelNames });
}

/** Batch delete models by id. */
export async function deleteModels(modelIds: string[]): Promise<void> {
  return await invoke('delete_models', { modelIds });
}

/** Test a model by sending a minimal chat completion request. */
export async function testModel(platformId: string, modelName: string): Promise<TestModelResult> {
  return await invoke('test_model', { platformId, modelName });
}

// ============================================================================
// API Key
// ============================================================================

export async function listKeys(platformId: string): Promise<ApiKey[]> {
  return await invoke('list_keys', { platformId });
}

export async function addKey(platformId: string, name: string, keyValue: string): Promise<ApiKey> {
  return await invoke('add_key', { platformId, name, keyValue });
}

export async function deleteKey(keyId: string): Promise<void> {
  return await invoke('delete_key', { keyId });
}

export async function enableKey(keyId: string): Promise<ApiKey> {
  return await invoke('enable_key', { keyId });
}

export async function disableKey(keyId: string, reason?: string): Promise<ApiKey> {
  return await invoke('disable_key', { keyId, reason });
}

export async function setKeyStatus(
  keyId: string,
  disabled: boolean,
  disabledReason?: string,
  disabledUntil?: number
): Promise<ApiKey> {
  return await invoke('set_key_status', {
    keyId,
    disabled,
    disabledReason: disabledReason || null,
    disabledUntil: disabledUntil || null,
  });
}

// ============================================================================
// Key-Model Association
// ============================================================================

export async function getKeysForModel(modelId: string): Promise<string[]> {
  return await invoke('get_keys_for_model', { modelId });
}

export async function associateKeyWithModel(keyId: string, modelId: string): Promise<void> {
  return await invoke('associate_key_with_model', { keyId, modelId });
}

export async function disassociateKeyFromModel(keyId: string, modelId: string): Promise<void> {
  return await invoke('disassociate_key_from_model', { keyId, modelId });
}

// ============================================================================
// Quota / Usage
// ============================================================================

export async function getModelUsage(modelId: string): Promise<ModelUsageEntry[]> {
  return await invoke('get_model_usage', { modelId });
}

export async function setAutoSwitch(enabled: boolean): Promise<void> {
  return await invoke('set_auto_switch_cmd', { enabled });
}

// ============================================================================
// Proxy
// ============================================================================

export async function getProxyStatus(): Promise<{ running: boolean; port: number }> {
  return await invoke('get_proxy_status');
}

export async function startProxy(): Promise<void> {
  return await invoke('start_proxy');
}

export async function stopProxy(): Promise<void> {
  return await invoke('stop_proxy');
}

// ============================================================================
// Token Stats (live session counters for the dashboard)
// ============================================================================

export interface TokenStats {
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  request_count: number;
  streaming_request_count: number;
  first_request_at: number;
  last_updated: number;
}

export interface RequestRecord {
  id: string;
  started_at: number;
  platform_id: string;
  model: string;
  key_id: string | null;
  endpoint: string;
  status: number;
  upstream_status: number | null;
  attempts: number;
  streaming: boolean;
  interrupted: boolean;
  first_ms: number | null;
  duration_ms: number;
  input_tokens: number | null;
  output_tokens: number | null;
  cached_tokens: number | null;
  total_tokens: number | null;
}

export interface RequestHistory {
  replace: boolean;
  limit: number;
  records: RequestRecord[];
  aggregate: TokenStats;
  per_platform: Record<string, TokenStats>;
}

export interface UsageKey {
  id: string;
  platform_id: string;
  name: string;
  active: boolean;
}

export function getRequestHistory(after?: string): Promise<RequestHistory> {
  return invoke('get_request_history', { after });
}

export function listUsageKeys(): Promise<UsageKey[]> {
  return invoke('list_usage_keys');
}

export async function getTokenStats(): Promise<TokenStats> {
  return await invoke('get_token_stats');
}

/** Per-platform token usage counters, keyed by platform_id. */
export async function getTokenStatsByPlatform(): Promise<Record<string, TokenStats>> {
  return await invoke('get_token_stats_by_platform');
}

export async function resetTokenStats(): Promise<void> {
  return await invoke('reset_token_stats');
}

/** Get the primary LAN IP address (for proxy host 0.0.0.0 display) */
export async function getLanIp(): Promise<string> {
  return await invoke('get_lan_ip');
}

/** Check for available updates — emits 'update:check_result' event on completion */
export async function checkForUpdates(): Promise<void> {
  return await invoke('check_for_updates');
}

/** Get current app version */
export async function getAppVersion(): Promise<string> {
  return await invoke('get_app_version');
}
