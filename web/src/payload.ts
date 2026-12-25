//! Canonical JSON body helper: CanonicalPayload serializes as { payload, value }.

export function payloadBody(detail: any): Record<string, any> {
  const candidate = detail?.payload?.value ?? detail?.payload;
  return candidate && typeof candidate === 'object' ? candidate : {};
}
