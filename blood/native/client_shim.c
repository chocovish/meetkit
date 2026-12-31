/* What an HTTP client needs besides sockets: TLS from AWS-LC, and name lookups that don't hold up
 * their caller.
 *
 * TLS works on memory only. The caller moves the encrypted bytes, so it can wait for many sockets
 * at once.
 */
#include <netdb.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#include <openssl/bio.h>
#include <openssl/err.h>
#include <openssl/ssl.h>
#include <openssl/x509.h>
#include <openssl/x509_vfy.h>

/* Where Linux distributions keep the certificates they trust. */
static const char *const ca_files[] = {
    "/etc/ssl/certs/ca-certificates.crt", /* Debian, Ubuntu, Alpine, Arch */
    "/etc/pki/tls/certs/ca-bundle.crt",   /* Fedora, RHEL */
    "/etc/ssl/ca-bundle.pem",             /* openSUSE */
    "/etc/ssl/cert.pem",
};

/* Trusts what SSL_CERT_FILE says, or else what the system does. NULL when neither can be read. */
SSL_CTX *mk_tls_ctx_new(void) {
    SSL_CTX *c = SSL_CTX_new(TLS_client_method());
    if (c == NULL) return NULL;
    const char *own = getenv("SSL_CERT_FILE");
    int ok = 0;
    if (own != NULL && *own != 0) {
        ok = SSL_CTX_load_verify_locations(c, own, NULL);
    } else {
        for (size_t i = 0; !ok && i < sizeof ca_files / sizeof *ca_files; i++)
            ok = access(ca_files[i], R_OK) == 0 && SSL_CTX_load_verify_locations(c, ca_files[i], NULL);
    }
    ok = ok && SSL_CTX_set_min_proto_version(c, TLS1_2_VERSION);
    ERR_clear_error();
    if (!ok) {
        SSL_CTX_free(c);
        return NULL;
    }
    SSL_CTX_set_verify(c, SSL_VERIFY_PEER, NULL);
    SSL_CTX_set_mode(c, SSL_MODE_ACCEPT_MOVING_WRITE_BUFFER);
    return c;
}

void mk_tls_ctx_free(SSL_CTX *c) { SSL_CTX_free(c); }

/* A connection to `host`, a name or an IP address without brackets. */
SSL *mk_tls_new(SSL_CTX *c, const uint8_t *host, size_t len) {
    char name[256];
    if (len == 0 || len >= sizeof name || memchr(host, 0, len) != NULL) return NULL;
    memcpy(name, host, len);
    name[len] = 0;
    SSL *s = SSL_new(c);
    BIO *in = BIO_new(BIO_s_mem()), *out = BIO_new(BIO_s_mem());
    if (s == NULL || in == NULL || out == NULL) {
        BIO_free(in);
        BIO_free(out);
        SSL_free(s);
        return NULL;
    }
    /* An empty buffer means "later", not the end. */
    BIO_set_mem_eof_return(in, -1);
    BIO_set_mem_eof_return(out, -1);
    SSL_set_bio(s, in, out);
    SSL_set_connect_state(s);
    /* Certificates name IP addresses differently, and those are never asked for by name. */
    int ok = X509_VERIFY_PARAM_set1_ip_asc(SSL_get0_param(s), name);
    if (!ok) ok = SSL_set1_host(s, name) && SSL_set_tlsext_host_name(s, name);
    ERR_clear_error();
    if (!ok) {
        SSL_free(s);
        return NULL;
    }
    return s;
}

void mk_tls_free(SSL *s) { SSL_free(s); }

/* Takes bytes that came from the socket. */
void mk_tls_feed(SSL *s, const uint8_t *data, size_t len) {
    if (len > 0) BIO_write(SSL_get_rbio(s), data, (int)len);
}

/* Copies bytes that are to go to the socket. 0 when there are none. */
uint32_t mk_tls_drain(SSL *s, uint8_t *out, size_t cap) {
    int n = BIO_read(SSL_get_wbio(s), out, (int)cap);
    return n > 0 ? (uint32_t)n : 0;
}

static int32_t result(SSL *s, int n) {
    if (n > 0) return n;
    int e = SSL_get_error(s, n);
    ERR_clear_error();
    if (e == SSL_ERROR_WANT_READ || e == SSL_ERROR_WANT_WRITE) return 0;
    return e == SSL_ERROR_ZERO_RETURN ? -2 : -1;
}

/* Both return a number of bytes, 0 to try again once more has been fed, -1 when the connection
 * failed, or -2 when the other side ended it. The handshake happens along the way. */
int32_t mk_tls_write(SSL *s, const uint8_t *data, size_t len) {
    ERR_clear_error();
    return result(s, SSL_write(s, data, (int)len));
}

int32_t mk_tls_read(SSL *s, uint8_t *out, size_t cap) {
    ERR_clear_error();
    return result(s, SSL_read(s, out, (int)cap));
}

/* Why the other side's certificate was refused, or nothing. */
uint32_t mk_tls_problem(SSL *s, uint8_t *out, size_t cap) {
    long why = SSL_get_verify_result(s);
    if (why == X509_V_OK) return 0;
    const char *text = X509_verify_cert_error_string(why);
    size_t n = strlen(text);
    if (n > cap) n = cap;
    memcpy(out, text, n);
    return (uint32_t)n;
}

/* ---------------------------------------------------------------- name lookups */

#define MAX_FOUND 8

typedef struct {
    /* The thread and whoever asked. The last one frees it. */
    atomic_int refs;
    atomic_int done;
    int32_t count;
    /* 4 or 6, then the address in network order. */
    uint8_t found[MAX_FOUND][17];
    char host[256];
} lookup;

static void lookup_release(lookup *l) {
    if (atomic_fetch_sub(&l->refs, 1) == 1) free(l);
}

static void *lookup_run(void *arg) {
    lookup *l = arg;
    struct addrinfo hints = {.ai_family = AF_UNSPEC, .ai_socktype = SOCK_STREAM}, *all = NULL;
    if (getaddrinfo(l->host, NULL, &hints, &all) == 0) {
        for (struct addrinfo *a = all; a != NULL && l->count < MAX_FOUND; a = a->ai_next) {
            uint8_t *to = l->found[l->count];
            if (a->ai_family == AF_INET) {
                to[0] = 4;
                memcpy(to + 1, &((struct sockaddr_in *)a->ai_addr)->sin_addr, 4);
            } else if (a->ai_family == AF_INET6) {
                to[0] = 6;
                memcpy(to + 1, &((struct sockaddr_in6 *)a->ai_addr)->sin6_addr, 16);
            } else {
                continue;
            }
            l->count++;
        }
        freeaddrinfo(all);
    }
    atomic_store(&l->done, 1);
    lookup_release(l);
    return NULL;
}

/* Starts to look up `host` on a thread of its own, since the C library can't do it any other way.
 * NULL when that isn't possible. */
lookup *mk_lookup_start(const uint8_t *host, size_t len) {
    lookup *l = calloc(1, sizeof *l);
    if (l == NULL || len == 0 || len >= sizeof l->host || memchr(host, 0, len) != NULL) {
        free(l);
        return NULL;
    }
    memcpy(l->host, host, len);
    atomic_init(&l->refs, 2);
    pthread_t t;
    sigset_t all, before;
    /* Signals are for the threads that wait for them. */
    sigfillset(&all);
    pthread_sigmask(SIG_SETMASK, &all, &before);
    int failed = pthread_create(&t, NULL, lookup_run, l);
    pthread_sigmask(SIG_SETMASK, &before, NULL);
    if (failed) {
        free(l);
        return NULL;
    }
    pthread_detach(t);
    return l;
}

/* The number of addresses found, or -1 while it is going on. `out` takes 8 entries of 17 bytes. */
int32_t mk_lookup_poll(const lookup *l, uint8_t *out) {
    if (!atomic_load(&l->done)) return -1;
    memcpy(out, l->found, sizeof l->found);
    return l->count;
}

/* Must follow every start. A lookup that is still going on ends by itself. */
void mk_lookup_free(lookup *l) { lookup_release(l); }
