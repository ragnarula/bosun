/** The host of `baseUrl`. An empty one calls the public API of the
 * provider `kind`, when it is given. */
export function hostText(
  baseUrl: string | null | undefined,
  kind?: string,
): string {
  if (!baseUrl) return kind ? `${kind} public API` : "public API";
  try {
    return new URL(baseUrl).host;
  } catch {
    return baseUrl;
  }
}
