/** Validate a URL before attaching credentials. HTTP is limited to loopback. */
export function validateCredentialUrl(value: string, hasCredentials: boolean): URL {
  const url = new URL(value);
  if (hasCredentials) {
    const loopback =
      url.hostname === "localhost" ||
      url.hostname === "[::1]" ||
      /^127(?:\.\d{1,3}){3}$/.test(url.hostname);
    if (
      url.username ||
      url.password ||
      (url.protocol !== "https:" && !(url.protocol === "http:" && loopback))
    ) {
      throw new Error(
        "Credentials require HTTPS or an HTTP loopback endpoint without URL credentials"
      );
    }
  }
  return url;
}
