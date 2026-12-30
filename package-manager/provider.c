/* OpenSSL 3 adapter for the offline Linux lab. No provider on the boot path. */
#include <openssl/evp.h>
#include <stddef.h>

int meow_digest(const unsigned char *data, size_t n, unsigned char out[32]) {
    unsigned int length = 0;
    return EVP_Digest(n ? data : (const unsigned char *)"", n, out, &length,
                      EVP_sha256(), NULL) == 1 && length == 32;
}

int meow_check(const unsigned char pk[32], const unsigned char sig[64],
               const unsigned char *msg, size_t n) {
    EVP_PKEY *key = EVP_PKEY_new_raw_public_key_ex(NULL, "ED25519", NULL, pk, 32);
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    int valid = key && ctx && n &&
        EVP_DigestVerifyInit(ctx, NULL, NULL, NULL, key) == 1 &&
        EVP_DigestVerify(ctx, sig, 64, msg, n) == 1;
    EVP_MD_CTX_free(ctx);
    EVP_PKEY_free(key);
    return valid;
}

#ifdef MEOW_FIXTURES
/* Present only in the unit test build. The private key never leaves EVP. */
void *meow_fixture_new(unsigned char pk[32]) {
    EVP_PKEY *key = EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
    size_t n = 32;
    if (key && EVP_PKEY_get_raw_public_key(key, pk, &n) == 1 && n == 32)
        return key;
    EVP_PKEY_free(key);
    return NULL;
}

int meow_fixture_sign(void *key, const unsigned char *msg, size_t n,
                      unsigned char sig[64]) {
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    size_t len = 64;
    int ok = ctx && key && n &&
        EVP_DigestSignInit(ctx, NULL, NULL, NULL, key) == 1 &&
        EVP_DigestSign(ctx, sig, &len, msg, n) == 1 && len == 64;
    EVP_MD_CTX_free(ctx);
    return ok;
}

void meow_fixture_drop(void *key) {
    EVP_PKEY_free(key);
}
#endif
