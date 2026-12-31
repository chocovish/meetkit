/* DTLS-SRTP handshakes and packet ciphers from AWS-LC, for the Blood server.
 *
 * Only what needs a vetted crypto library lives here. STUN, SRTP framing, RTP, RTCP, SDP and
 * bandwidth estimation are written in Blood.
 *
 * A connection is used by one worker thread at a time. The context is shared and only read. No
 * pointer given by the caller is kept.
 */
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/aead.h>
#include <openssl/aes.h>
#include <openssl/bio.h>
#include <openssl/bn.h>
#include <openssl/ec.h>
#include <openssl/ec_key.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/hmac.h>
#include <openssl/nid.h>
#include <openssl/rand.h>
#include <openssl/sha.h>
#include <openssl/ssl.h>
#include <openssl/x509.h>

#define MTU 1200
#define MAX_FLIGHT 16

typedef struct {
    SSL_CTX *ssl;
    BIO_METHOD *bio;
    uint8_t fingerprint[32];
} mk_dtls_ctx;

typedef struct {
    uint16_t len;
    uint8_t data[1500];
} datagram;

typedef struct {
    SSL *ssl;
    /* The datagram being read. Only set during a call. */
    const uint8_t *in;
    size_t in_len;
    datagram *out[MAX_FLIGHT];
    unsigned out_count;
    int done;
    int failed;
} mk_dtls;

static int bio_write(BIO *b, const char *data, int len) {
    mk_dtls *d = BIO_get_data(b);
    if (len <= 0 || len > 1500) return -1;
    if (d->out_count == MAX_FLIGHT) return len; /* Lost, as a network might. It is sent again. */
    datagram *g = malloc(sizeof *g);
    if (g == NULL) return -1;
    g->len = (uint16_t)len;
    memcpy(g->data, data, (size_t)len);
    d->out[d->out_count++] = g;
    return len;
}

static int bio_read(BIO *b, char *out, int cap) {
    mk_dtls *d = BIO_get_data(b);
    BIO_clear_retry_flags(b);
    if (d->in == NULL) {
        BIO_set_retry_read(b);
        return -1;
    }
    int n = d->in_len < (size_t)cap ? (int)d->in_len : cap;
    memcpy(out, d->in, (size_t)n);
    d->in = NULL;
    return n;
}

static long bio_ctrl(BIO *b, int cmd, long num, void *ptr) {
    (void)b; (void)num; (void)ptr;
    switch (cmd) {
        case BIO_CTRL_FLUSH: return 1;
        case BIO_CTRL_DGRAM_QUERY_MTU: return MTU;
        default: return 0;
    }
}

static int bio_create(BIO *b) {
    BIO_set_init(b, 1);
    return 1;
}

/* The other side's certificate is checked against the fingerprint in its SDP instead. */
static enum ssl_verify_result_t accept_any(SSL *ssl, uint8_t *alert) {
    (void)ssl; (void)alert;
    return ssl_verify_ok;
}

static int digest_cert(X509 *cert, uint8_t out[32]) {
    unsigned len = 0;
    return X509_digest(cert, EVP_sha256(), out, &len) == 1 && len == 32;
}

static X509 *self_signed(EVP_PKEY *key) {
    X509 *x = X509_new();
    if (x == NULL) return NULL;
    uint64_t serial = 0;
    RAND_bytes((uint8_t *)&serial, sizeof serial);
    BIGNUM *n = BN_new();
    int ok = n != NULL && BN_set_u64(n, serial >> 1) && BN_to_ASN1_INTEGER(n, X509_get_serialNumber(x)) != NULL;
    BN_free(n);
    ok = ok && X509_set_version(x, 2) && X509_gmtime_adj(X509_getm_notBefore(x), -86400) != NULL &&
         X509_gmtime_adj(X509_getm_notAfter(x), 365L * 86400) != NULL && X509_set_pubkey(x, key);
    X509_NAME *name = X509_get_subject_name(x);
    ok = ok && X509_NAME_add_entry_by_txt(name, "CN", MBSTRING_ASC, (const uint8_t *)"WebRTC", -1, -1, 0) &&
         X509_set_issuer_name(x, name) && X509_sign(x, key, EVP_sha256()) > 0;
    if (!ok) {
        X509_free(x);
        return NULL;
    }
    return x;
}

mk_dtls_ctx *mk_dtls_ctx_new(void) {
    mk_dtls_ctx *c = calloc(1, sizeof *c);
    EC_KEY *ec = EC_KEY_new_by_curve_name(NID_X9_62_prime256v1);
    EVP_PKEY *key = EVP_PKEY_new();
    X509 *cert = NULL;
    int ok = c != NULL && ec != NULL && key != NULL && EC_KEY_generate_key(ec) && EVP_PKEY_set1_EC_KEY(key, ec);
    if (ok) cert = self_signed(key);
    ok = ok && cert != NULL && digest_cert(cert, c->fingerprint);
    if (ok) {
        c->bio = BIO_meth_new(BIO_get_new_index() | BIO_TYPE_SOURCE_SINK, "meetkit");
        c->ssl = SSL_CTX_new(DTLS_method());
        ok = c->bio != NULL && c->ssl != NULL && BIO_meth_set_write(c->bio, bio_write) &&
             BIO_meth_set_read(c->bio, bio_read) && BIO_meth_set_ctrl(c->bio, bio_ctrl) &&
             BIO_meth_set_create(c->bio, bio_create) &&
             SSL_CTX_set_min_proto_version(c->ssl, DTLS1_2_VERSION) &&
             SSL_CTX_set_max_proto_version(c->ssl, DTLS1_2_VERSION) && SSL_CTX_use_certificate(c->ssl, cert) &&
             SSL_CTX_use_PrivateKey(c->ssl, key) &&
             /* 0 means success for this one. */
             SSL_CTX_set_tlsext_use_srtp(
                 c->ssl, "SRTP_AEAD_AES_256_GCM:SRTP_AEAD_AES_128_GCM:SRTP_AES128_CM_SHA1_80") == 0;
    }
    if (ok) {
        SSL_CTX_set_custom_verify(c->ssl, SSL_VERIFY_PEER | SSL_VERIFY_FAIL_IF_NO_PEER_CERT, accept_any);
        SSL_CTX_set_session_cache_mode(c->ssl, SSL_SESS_CACHE_OFF);
        SSL_CTX_set_options(c->ssl, SSL_OP_NO_TICKET);
    }
    X509_free(cert);
    EVP_PKEY_free(key);
    EC_KEY_free(ec);
    ERR_clear_error();
    if (!ok) {
        if (c != NULL) {
            SSL_CTX_free(c->ssl);
            BIO_meth_free(c->bio);
        }
        free(c);
        return NULL;
    }
    return c;
}

void mk_dtls_ctx_fingerprint(const mk_dtls_ctx *c, uint8_t *out) { memcpy(out, c->fingerprint, 32); }

void mk_dtls_free(mk_dtls *d) {
    for (unsigned i = 0; i < d->out_count; i++) free(d->out[i]);
    SSL_free(d->ssl);
    free(d);
}

mk_dtls *mk_dtls_new(const mk_dtls_ctx *c, int32_t client) {
    mk_dtls *d = calloc(1, sizeof *d);
    if (d == NULL) return NULL;
    d->ssl = SSL_new(c->ssl);
    BIO *bio = BIO_new(c->bio);
    if (d->ssl == NULL || bio == NULL) {
        BIO_free(bio);
        SSL_free(d->ssl);
        free(d);
        return NULL;
    }
    BIO_set_data(bio, d);
    SSL_set_bio(d->ssl, bio, bio);
    SSL_set_options(d->ssl, SSL_OP_NO_QUERY_MTU);
    SSL_set_mtu(d->ssl, MTU);
    if (client) SSL_set_connect_state(d->ssl);
    else SSL_set_accept_state(d->ssl);
    return d;
}

static int32_t advance(mk_dtls *d) {
    if (d->failed) return -1;
    if (!d->done) {
        int r = SSL_do_handshake(d->ssl);
        if (r == 1) {
            d->done = 1;
        } else {
            int e = SSL_get_error(d->ssl, r);
            if (e != SSL_ERROR_WANT_READ && e != SSL_ERROR_WANT_WRITE) d->failed = 1;
        }
    }
    if (d->done && !d->failed) {
        /* No data is expected. This takes repeated flights and the closing alert. */
        uint8_t skip[2048];
        int r = SSL_read(d->ssl, skip, sizeof skip);
        if (r <= 0 && SSL_get_error(d->ssl, r) == SSL_ERROR_ZERO_RETURN) {
            ERR_clear_error();
            return 2;
        }
    }
    ERR_clear_error();
    return d->failed ? -1 : d->done;
}

/* 0: going on, 1: connected, 2: closed by the other side, -1: failed. An empty packet starts. */
int32_t mk_dtls_input(mk_dtls *d, const uint8_t *data, size_t len) {
    ERR_clear_error();
    d->in = len > 0 ? data : NULL;
    d->in_len = len;
    int32_t r = advance(d);
    d->in = NULL;
    return r;
}

/* Copies the next datagram to send, or returns 0. */
uint32_t mk_dtls_output(mk_dtls *d, uint8_t *out, size_t cap) {
    if (d->out_count == 0) return 0;
    datagram *g = d->out[0];
    uint32_t n = g->len <= cap ? g->len : 0;
    memcpy(out, g->data, n);
    free(g);
    d->out_count--;
    memmove(d->out, d->out + 1, d->out_count * sizeof d->out[0]);
    return n;
}

/* Milliseconds until something must be sent again, or -1. */
int64_t mk_dtls_timeout(const mk_dtls *d) {
    struct timeval t;
    if (d->done || d->failed || !DTLSv1_get_timeout(d->ssl, &t)) return -1;
    return (int64_t)t.tv_sec * 1000 + t.tv_usec / 1000;
}

void mk_dtls_on_timeout(mk_dtls *d) {
    if (DTLSv1_handle_timeout(d->ssl) < 0) d->failed = 1;
    ERR_clear_error();
}

void mk_dtls_shutdown(mk_dtls *d) {
    if (d->done) SSL_shutdown(d->ssl);
    ERR_clear_error();
}

/* The negotiated SRTP profile, or 0. Also copies the hash of the other side's certificate and the
 * keying material: client key, server key, client salt, server salt. `keys` holds 88 bytes. */
uint32_t mk_dtls_finish(const mk_dtls *d, uint8_t *fingerprint, uint8_t *keys) {
    const SRTP_PROTECTION_PROFILE *p = SSL_get_selected_srtp_profile(d->ssl);
    X509 *cert = SSL_get_peer_certificate(d->ssl);
    size_t len = 0;
    int ok = p != NULL && cert != NULL && digest_cert(cert, fingerprint);
    X509_free(cert);
    if (!ok) return 0;
    switch (p->id) {
        case SRTP_AEAD_AES_256_GCM: len = 2 * (32 + 12); break;
        case SRTP_AEAD_AES_128_GCM: len = 2 * (16 + 12); break;
        case SRTP_AES128_CM_SHA1_80: len = 2 * (16 + 14); break;
        default: return 0;
    }
    static const char label[] = "EXTRACTOR-dtls_srtp";
    ok = SSL_export_keying_material(d->ssl, keys, len, label, sizeof label - 1, NULL, 0, 0);
    ERR_clear_error();
    return ok ? (uint32_t)p->id : 0;
}

/* ---------------------------------------------------------------- packet ciphers */

/* One direction of one stream type: AES-GCM, or AES-CTR with HMAC-SHA1. */
typedef struct {
    int gcm;
    EVP_AEAD_CTX aead;
    AES_KEY aes;
    HMAC_CTX hmac;
} mk_cipher;

mk_cipher *mk_cipher_gcm(const uint8_t *key, size_t len) {
    mk_cipher *c = calloc(1, sizeof *c);
    if (c == NULL) return NULL;
    c->gcm = 1;
    const EVP_AEAD *a = len == 32 ? EVP_aead_aes_256_gcm() : EVP_aead_aes_128_gcm();
    if (!EVP_AEAD_CTX_init(&c->aead, a, key, len, 16, NULL)) {
        free(c);
        return NULL;
    }
    return c;
}

mk_cipher *mk_cipher_ctr(const uint8_t *key, size_t len, const uint8_t *auth, size_t auth_len) {
    mk_cipher *c = calloc(1, sizeof *c);
    if (c == NULL) return NULL;
    HMAC_CTX_init(&c->hmac);
    if (AES_set_encrypt_key(key, (unsigned)len * 8, &c->aes) != 0 ||
        !HMAC_Init_ex(&c->hmac, auth, auth_len, EVP_sha1(), NULL)) {
        HMAC_CTX_cleanup(&c->hmac);
        free(c);
        return NULL;
    }
    return c;
}

void mk_cipher_free(mk_cipher *c) {
    if (c->gcm) EVP_AEAD_CTX_cleanup(&c->aead);
    else HMAC_CTX_cleanup(&c->hmac);
    OPENSSL_cleanse(c, sizeof *c);
    free(c);
}

/* Encrypts buf[head..len - 16] in place and puts the tag at the end. The first `head` bytes are
 * authenticated only. */
int32_t mk_gcm_seal(const mk_cipher *c, const uint8_t *iv, uint8_t *buf, size_t len, uint32_t head) {
    size_t out = 0;
    if (len < (size_t)head + 16) return 0;
    size_t body = len - head - 16;
    return EVP_AEAD_CTX_seal(&c->aead, buf + head, &out, body + 16, iv, 12, buf + head, body, buf, head);
}

/* The other way around. Authenticates `aad` when it isn't empty, else the first `head` bytes. */
int32_t mk_gcm_open(const mk_cipher *c, const uint8_t *iv, uint8_t *buf, size_t len, uint32_t head,
                    const uint8_t *aad, size_t aad_len) {
    size_t out = 0;
    if (len < (size_t)head + 16) return 0;
    if (aad_len == 0) {
        aad = buf;
        aad_len = head;
    }
    size_t body = len - head;
    int ok = EVP_AEAD_CTX_open(&c->aead, buf + head, &out, body, iv, 12, buf + head, body, aad, aad_len);
    if (!ok) ERR_clear_error();
    return ok;
}

void mk_ctr_crypt(const mk_cipher *c, const uint8_t *iv, uint8_t *buf, size_t len, uint32_t head) {
    uint8_t counter[16], block[16];
    unsigned used = 0;
    memcpy(counter, iv, 16);
    if (len > head) AES_ctr128_encrypt(buf + head, buf + head, len - head, &c->aes, counter, block, &used);
}

/* HMAC-SHA1 over the packet, and over `roc` for RTP. Writes 20 bytes. */
void mk_ctr_tag(mk_cipher *c, const uint8_t *data, size_t len, const uint8_t *roc, size_t roc_len, uint8_t *out) {
    unsigned n = 20;
    HMAC_Init_ex(&c->hmac, NULL, 0, NULL, NULL);
    HMAC_Update(&c->hmac, data, len);
    if (roc_len > 0) HMAC_Update(&c->hmac, roc, roc_len);
    HMAC_Final(&c->hmac, out, &n);
}

/* One block, for the SRTP key derivation. */
void mk_aes_block(const uint8_t *key, size_t len, const uint8_t *in, uint8_t *out) {
    AES_KEY k;
    AES_set_encrypt_key(key, (unsigned)len * 8, &k);
    AES_encrypt(in, out, &k);
    OPENSSL_cleanse(&k, sizeof k);
}

void mk_random(uint8_t *out, size_t len) { RAND_bytes(out, len); }

/* Socket options and addresses that the standard library doesn't offer. They work on descriptors
 * it opened. */
#include <arpa/inet.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>

/* Asks for room for bursts. The kernel may grant less. */
void mk_sock_buffers(int32_t fd, int32_t bytes) {
    setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &bytes, sizeof bytes);
    setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &bytes, sizeof bytes);
}

void mk_sock_nodelay(int32_t fd) {
    int on = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, sizeof on);
}

/* The other side's address, or our own. Writes the IP to out[0..16], the port to out[16..18], both
 * in network order. Returns 4 or 6, or 0 when there is none. */
int32_t mk_sock_addr(int32_t fd, int32_t peer, uint8_t *out) {
    struct sockaddr_storage a;
    socklen_t len = sizeof a;
    memset(&a, 0, sizeof a);
    int r = peer ? getpeername(fd, (struct sockaddr *)&a, &len) : getsockname(fd, (struct sockaddr *)&a, &len);
    if (r != 0) return 0;
    if (a.ss_family == AF_INET) {
        const struct sockaddr_in *v4 = (const struct sockaddr_in *)&a;
        memcpy(out, &v4->sin_addr, 4);
        memcpy(out + 16, &v4->sin_port, 2);
        return 4;
    }
    if (a.ss_family == AF_INET6) {
        const struct sockaddr_in6 *v6 = (const struct sockaddr_in6 *)&a;
        memcpy(out, &v6->sin6_addr, 16);
        memcpy(out + 16, &v6->sin6_port, 2);
        return 6;
    }
    return 0;
}
