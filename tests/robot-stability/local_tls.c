/* Test-only TLS endpoints. No default trust store, file I/O or network BIO. */
#include <openssl/ssl.h>
#include <openssl/x509v3.h>
#include <openssl/err.h>
#include <stdint.h>
#include <string.h>

enum verdict { OK=1, EXPIRED=2, NAME=3, ROOT=4, REDIRECT=5, OTHER=6, FUTURE=7 };
enum scenario { GOOD, OLD, WRONG, UNKNOWN, MOVED, NEWER };
static int extension(X509 *x,int kind,const char *value) {
    X509_EXTENSION *item=X509V3_EXT_conf_nid(NULL,NULL,kind,value);
    if(!item) return 0;
    int result=X509_add_ext(x,item,-1);
    X509_EXTENSION_free(item);
    return result;
}
static X509 *identity(EVP_PKEY *key,X509 *issuer,EVP_PKEY *parent,int mode) {
    X509 *x=X509_new();
    const int root=issuer==NULL;
    const char *cn=root?"MEOW SDK ephemeral fixture":"desk.test";
    const char *begin=(!root && mode==NEWER)?"20300101000000Z":"20200101000000Z";
    const char *end=(!root && mode==OLD)?"20230101000000Z":"20350101000000Z";
    if(x && X509_set_version(x,2)==1 && ASN1_INTEGER_set(X509_get_serialNumber(x),root?1:2)==1
       && ASN1_TIME_set_string_X509(X509_getm_notBefore(x),begin)
       && ASN1_TIME_set_string_X509(X509_getm_notAfter(x),end)
       && X509_set_pubkey(x,key)==1
       && X509_NAME_add_entry_by_txt(X509_get_subject_name(x),"CN",MBSTRING_ASC,(const unsigned char*)cn,-1,-1,0)==1
       && X509_set_issuer_name(x,X509_get_subject_name(root?x:issuer))==1
       && extension(x,NID_basic_constraints,root?"critical,CA:TRUE,pathlen:0":"critical,CA:FALSE")
       && extension(x,NID_key_usage,root?"critical,keyCertSign,cRLSign":"critical,digitalSignature")
       && (root || (extension(x,NID_ext_key_usage,"serverAuth")
         && extension(x,NID_subject_alt_name,mode==WRONG?"DNS:other.test":"DNS:desk.test")))
       && X509_sign(x,parent,EVP_sha256())>0) return x;
    X509_free(x);
    return NULL;
}
static int failure(SSL *client) {
    switch(SSL_get_verify_result(client)) {
        case X509_V_ERR_CERT_HAS_EXPIRED:return EXPIRED;
        case X509_V_ERR_CERT_NOT_YET_VALID:return FUTURE;
        case X509_V_ERR_HOSTNAME_MISMATCH:return NAME;
        case X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY:
        case X509_V_ERR_UNABLE_TO_VERIFY_LEAF_SIGNATURE:
        case X509_V_ERR_SELF_SIGNED_CERT_IN_CHAIN:return ROOT;
        default:return OTHER;
    }
}
static int pump(SSL *s) {
    if(SSL_is_init_finished(s)) return 1;
    ERR_clear_error();
    int r=SSL_do_handshake(s);
    if(r==1) return 1;
    int e=SSL_get_error(s,r);
    return e==SSL_ERROR_WANT_READ || e==SSL_ERROR_WANT_WRITE;
}
static int deliver(SSL *from,SSL *to,const char *msg,char out[256]) {
    size_t sent=0,got=0;
    size_t len=strlen(msg);
    if(len>=256 || !SSL_write_ex(from,msg,len,&sent) || sent!=len ||
       !SSL_read_ex(to,out,255,&got) || got!=len) return 0;
    out[got]=0;
    return memcmp(msg,out,len)==0;
}
int memory_https(unsigned mode,int64_t when,uint8_t *result,size_t n) {
    if(mode>NEWER || !result || n!=5 || when!=1767225600) return OTHER;
    ERR_clear_error();
    const char get[]="GET /status HTTP/1.1\r\nHost: desk.test\r\nConnection: close\r\n\r\n";
    const char response[]="HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nready";
    const char redirect[]="HTTP/1.1 302 Found\r\nLocation: https://other.test/\r\nContent-Length: 0\r\n\r\n";
    int verdict=OTHER;
    SSL_CTX *server=SSL_CTX_new(TLS_server_method()),*client=SSL_CTX_new(TLS_client_method());
    SSL *a=NULL,*b=NULL;
    BIO *x=NULL,*y=NULL;
    char buf[256]={0};
    EVP_PKEY *ca=EVP_PKEY_Q_keygen(NULL,NULL,"EC","prime256v1");
    EVP_PKEY *key=EVP_PKEY_Q_keygen(NULL,NULL,"EC","prime256v1");
    X509 *root=ca?identity(ca,NULL,ca,mode):NULL;
    X509 *leaf=(root && key)?identity(key,root,ca,mode):NULL;
    if(!client || !server || !leaf ||
       !SSL_CTX_set_min_proto_version(client,TLS1_3_VERSION) ||
       !SSL_CTX_set_min_proto_version(server,TLS1_3_VERSION) ||
       !SSL_CTX_use_certificate(server,leaf) || !SSL_CTX_use_PrivateKey(server,key) ||
       !SSL_CTX_check_private_key(server)) goto done;
    SSL_CTX_set_verify(client,SSL_VERIFY_PEER,NULL);
    if(mode!=UNKNOWN && !X509_STORE_add_cert(SSL_CTX_get_cert_store(client),root)) goto done;
    a=SSL_new(client);
    b=SSL_new(server);
    if(!a || !b || !SSL_set1_host(a,"desk.test") || !SSL_set_tlsext_host_name(a,"desk.test")) goto done;
    X509_VERIFY_PARAM_set_time(SSL_get0_param(a),(time_t)when);
    if(BIO_new_bio_pair(&x,16384,&y,16384)!=1) goto done;
    SSL_set_bio(a,x,x); SSL_set_bio(b,y,y);
    SSL_set_connect_state(a); SSL_set_accept_state(b);
    for(unsigned i=0;i<48;i++) {
        if(!pump(a) || !pump(b)) {verdict=failure(a);goto done;}
        if(SSL_is_init_finished(a) && SSL_is_init_finished(b)) break;
    }
    if(!SSL_is_init_finished(a) || !SSL_is_init_finished(b) ||
       SSL_version(a)!=TLS1_3_VERSION || SSL_get_verify_result(a)!=X509_V_OK ||
       !SSL_get0_peer_certificate(a)) goto done;
    if(!deliver(a,b,get,buf) || !deliver(b,a,mode==MOVED?redirect:response,buf)) goto done;
    if(strncmp(buf,"HTTP/1.1 3",10)==0) {verdict=REDIRECT;goto done;}
    if(strcmp(buf,response)!=0) goto done;
    memcpy(result,buf+sizeof(response)-1-5,5);
    verdict=OK;
done:
    SSL_free(a);SSL_free(b);SSL_CTX_free(client);SSL_CTX_free(server);
    X509_free(leaf);X509_free(root);EVP_PKEY_free(ca);EVP_PKEY_free(key);
    ERR_clear_error();
    return verdict;
}
