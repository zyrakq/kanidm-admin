// User-facing error text for customization mutations. The management
// API requires an authenticated session (401 when it expired) and a
// live write window for every mutation (403 reauth_required when the
// step-up prompt was cancelled or is not permitted).

import { msg } from '@lit/localize';
import { ApiError } from '@/shared/services/http-client';

export function customizationErrorText(
  error: unknown,
  fallback: string
): string {
  if (error instanceof ApiError) {
    if (error.status === 401 || error.code === 'session_expired') {
      return msg('Your session has expired. Please sign in again.');
    }
    if (error.status === 403) {
      return error.code === 'reauth_required'
        ? msg('Elevated access required')
        : msg('Access denied');
    }
    return error.message || fallback;
  }
  return fallback;
}
