#ifndef HAMN_SERVICE_DEFINITION_H
#define HAMN_SERVICE_DEFINITION_H

#include <stddef.h>
#include <stdint.h>

#include "cjson/cJSON.h"
#include "core/profile.h"

/*
 * What a service is: the settings of `kind: Service`, read from the file that
 * `vm apply` takes and stored in ~/.hamn/<name>/config.yaml.
 *
 *   definition file                     config.yaml
 *     apiVersion: hamn/v1                 kind: Service
 *     kind: Service                       <the keys of spec>
 *     metadata: {name: web}               stored: {imageId, rootDisk, secrets}
 *     spec: <the keys of service_fields>
 *
 * Both are read by one parser driven by service_fields, which is also the
 * source of the writer, the comparison and the JSON form, so a setting that is
 * in the table cannot be forgotten in one of them. Keys come in any order,
 * kind after spec included. `stored` is what Hamn adds; a definition file that
 * holds it is refused. Earlier versions of Hamn know no key `kind` in
 * config.yaml and refuse the file.
 *
 * Checks come in two layers. What a definition must be by itself is checked on
 * every read, also when a service wakes. What it must be beside the files and
 * the other services of this Mac (service_definition_resolve,
 * service_set_check) is checked only when it is applied: a wake does not fail
 * because the folder of a Dockerfile is gone.
 *
 * Errors: -1 with errno (EINVAL for a definition that breaks a rule, ENOMEM,
 * or that of the failed call) and a reason in printable ASCII that names the
 * key, with the line where there is one. A reason never holds a value, nor a
 * key or name that is not a valid one: `secretEnv: [KEY=value]` is a likely
 * mistake.
 *
 * Threads: no global state; every function may run on any thread. Nothing
 * here has a deadline except where said.
 */

/* Capacity, with the terminating NUL, of a reason. It can hold a path. */
#define SERVICE_REASON_CAP 2048
/* The hex SHA-256 of config.yaml's bytes: the version of a definition. */
#define SERVICE_VERSION_CAP 65

/* Files in the profile directory whose names the definition fixes. */
#define SERVICE_DATA_DISK "data.img"
/* A root disk is "root-<1 to 64 letters, digits or '-'>.img". Each change of a
 * definition takes a new name, and `stored.rootDisk` says which one counts. */
#define SERVICE_ROOT_DISK_PREFIX "root-"

struct service_list {
    char **items; /* owned, count strings */
    size_t count;
};

struct service_pair {
    char *name;
    char *value;
};

/* Sorted by name, byte for byte: the order in a file means nothing. */
struct service_map {
    struct service_pair *items; /* owned */
    size_t count;
};

enum service_protocol {
    SERVICE_PROTOCOL_NONE = 0,
    SERVICE_PROTOCOL_HTTP,
    SERVICE_PROTOCOL_TCP,
};

/* Zero is a valid empty value. All strings are owned: service_definition_free
 * releases them, also after a failed read. An absent setting is NULL, 0 or
 * empty; an empty list or map in a file is the same as none. */
struct service_definition {
    char name[PROFILE_NAME_CAP];
    char dir[PROFILE_PATH_CAP]; /* of service_definition_read, else "" */

    char *image_profile;        /* the Docker VM that has or builds the image */
    /* Exactly one of build_context and image_reference is set. After
     * service_definition_resolve, and in config.yaml, the two paths are
     * absolute without symbolic links and both set. */
    char *build_context;
    char *build_dockerfile;
    struct service_map build_args;
    struct service_list build_secrets; /* names */
    char *image_reference;

    struct service_list command; /* replaces ENTRYPOINT, and then CMD too */
    struct service_list args;    /* replaces CMD */
    unsigned port;
    char *listen;                /* see service_address_parse; NULL: none */
    enum service_protocol protocol; /* never NONE when listen is set */
    unsigned idle_seconds;       /* 0: never sleeps */
    unsigned cpus, mem_mib, root_gib;
    char *data_mount_point;      /* NULL: no data disk */
    unsigned data_gib;
    struct service_list connects;
    struct service_map env;
    struct service_list secret_env; /* names */
    int at_login;

    /* Only in config.yaml. */
    char *image_id;             /* "sha256:<64 hex digits>" */
    char *root_disk;            /* a file name in dir */
    struct service_map secrets; /* the value of each name in secret_env */
};

enum service_field_type {
    SERVICE_FIELD_OBJECT,  /* a mapping of the fields below its key */
    SERVICE_FIELD_NUMBER,  /* unsigned; plain decimal digits, no leading 0 */
    SERVICE_FIELD_BOOLEAN, /* int; plain true or false */
    SERVICE_FIELD_WORD,    /* enum; one of `words` */
    SERVICE_FIELD_TEXT,    /* char * */
    SERVICE_FIELD_LIST,    /* struct service_list */
    SERVICE_FIELD_MAP,     /* struct service_map */
};

enum service_field_flag {
    SERVICE_FIELD_REQUIRED = 1u << 0, /* within the mapping that holds it */
    SERVICE_FIELD_STORED = 1u << 1,   /* only in config.yaml */
    /* The value may be shown. Without it the results name the key, and of a
     * map the names: an argument or a variable can hold a credential. */
    SERVICE_FIELD_SHOWN = 1u << 2,
};

/* Whose rules. image.profile names a Docker VM of Hamn on POSIX and a WSL
 * distribution on Windows, whose name can hold a dot, and the paths that
 * config.yaml holds are those of the system that wrote it. All else is the
 * same. The functions of this file mean POSIX; definition_internal.h has those
 * that take rules. */
enum service_rules {
    SERVICE_RULES_POSIX,
    SERVICE_RULES_WINDOWS,
};

/* One key. The limits and names that a schema needs are here and nowhere
 * else; the rules that relate keys to each other are in definition_parse.c
 * (definition_violation). A scalar of TEXT, LIST and MAP is taken as its text,
 * whether or not it is quoted, so `PORT: 80` is the text "80". */
struct service_field {
    const char *key;    /* below spec, such as "image.build.context" */
    enum service_field_type type;
    unsigned flags;     /* service_field_flag bits */
    unsigned min, max;  /* NUMBER: value; TEXT: bytes; LIST, MAP: entries */
    unsigned item_max;  /* LIST, MAP: bytes of an entry or a value */
    /* What TEXT, each entry of a LIST or each name of a MAP matches: a POSIX
     * extended expression that means the same in a JSON Schema. NULL: any.
     * That of image.profile is for SERVICE_RULES_POSIX. */
    const char *pattern;
    const char *const *words; /* WORD: NULL-terminated; the first one is 1 */
    size_t offset;      /* in struct service_definition; not for OBJECT */
};
#define SERVICE_FIELDS 28
extern const struct service_field service_fields[SERVICE_FIELDS];
/* The longest name in a map. */
#define SERVICE_MAP_NAME_MAX 128

/* The version of a text: its hex SHA-256. */
void service_text_version(const char *text, size_t length,
                          char version[SERVICE_VERSION_CAP]);

void service_definition_free(struct service_definition *definition);

/* Reads a definition file's text of length bytes, at most
 * PROFILE_DEFINITION_CAP. The paths of build are left as written. ENOTSUP: it
 * has kind: Profile. */
int service_definition_parse(const char *text, size_t length,
                             struct service_definition *definition,
                             char reason[SERVICE_REASON_CAP]);

/* Checks and resolves the build paths of the definition read from the file at
 * path; does nothing without build. The context is relative to the folder that
 * holds the file, and the Dockerfile, "Dockerfile" by default, to the context.
 * With symbolic links followed, both must exist inside that folder, and the
 * context must not be HOME, a folder above it or "/", so that a slip does not
 * send the home folder to a build. The same holds for the folder that the
 * Dockerfile is in: docker offers that whole folder to the build too. */
int service_definition_resolve(struct service_definition *definition,
                               const char *path,
                               char reason[SERVICE_REASON_CAP]);

/* Reads the stored definition of service name; creates nothing. ENOENT: the
 * profile has no config.yaml; EINVAL also for a Docker profile. A deleted
 * service is read like any other. EEXIST: service_name_spelled refuses the
 * name. version, unless NULL, receives the version
 * of the very bytes that were read, "" on failure. */
int service_definition_read(const char *name,
                            struct service_definition *definition,
                            char version[SERVICE_VERSION_CAP],
                            char reason[SERVICE_REASON_CAP]);

/* The definition of service name in text, which is what config.yaml held: for
 * a copy kept elsewhere, such as that in service/record.h. dir is left "". */
int service_definition_parse_stored(const char *name, const char *text,
                                    size_t length,
                                    struct service_definition *definition,
                                    char reason[SERVICE_REASON_CAP]);

/* The text of config.yaml for definition: *text is owned, NUL-terminated and
 * reads back as the same settings. EINVAL for a definition that the reader
 * would refuse, EOVERFLOW beyond PROFILE_DEFINITION_CAP, EILSEQ for text that
 * is not UTF-8. */
int service_definition_text(const struct service_definition *definition,
                            char **text, size_t *length,
                            char reason[SERVICE_REASON_CAP]);

/* Replaces dir/config.yaml atomically (0600). dir exists. Nothing is written
 * for a definition that service_definition_text refuses; another failure is
 * that of fs_write_file_atomic, after which the file may be replaced. */
int service_definition_save(const struct service_definition *definition,
                            char version[SERVICE_VERSION_CAP],
                            char reason[SERVICE_REASON_CAP]);

/* The fields in which two definitions differ: bit (1u << index) for each entry
 * of service_fields, never for an OBJECT. name and dir are not compared. */
uint32_t service_definition_diff(const struct service_definition *a,
                                 const struct service_definition *b);

/* The differences for a person or a program, or NULL without memory: an array
 * of {"key"}, with "from" and "to" (null when absent) for a field that may be
 * shown, and with "names" for a map: those added, removed or changed. A
 * changed secret counts as a change of "secretEnv", which has "names" too. A
 * new image is "image.id"; one that `after` does not know yet, and the root
 * disk, are left out. No value of env, args or a secret is in it. */
cJSON *service_definition_changes(const struct service_definition *before,
                                  const struct service_definition *after);

/* The definition for the Rust side, which reads no YAML, or NULL without
 * memory: "name" and the keys of spec, nested as in the file, absent ones left
 * out. env is an array of its names, command and args are left out, and
 * nothing of `stored` is in it. image.build.args has its values, since the
 * build needs them: do not print that member. */
cJSON *service_definition_json(const struct service_definition *definition);

/* The value of a name in map, or NULL. */
const char *service_map_get(const struct service_map *map, const char *name);
/* Adds or replaces one entry. -1 without memory. */
int service_map_set(struct service_map *map, const char *name,
                    const char *value);
void service_list_free(struct service_list *list);

/* What the locks, the VM probe and admission take of a service. */
void service_definition_profile(const struct service_definition *definition,
                                struct profile *profile);

/* A listen address: "127.0.0.1:<port>" or "[::1]:<port>", written in exactly
 * one way, so equal addresses are equal text. */
struct service_address {
    int family;    /* AF_INET or AF_INET6 */
    char host[16]; /* "127.0.0.1" or "::1" */
    uint16_t port;
};
int service_address_parse(const char *text, struct service_address *address);

/* Whether every Unix socket of a service in directory dir has a path that
 * fits struct sockaddr_un. The longest name is vmrun.sock. */
int service_socket_paths_fit(const char *dir);

/* ---- Several services ---- */

enum service_entry_state {
    SERVICE_ENTRY_SERVICE,
    SERVICE_ENTRY_DOCKER,
    SERVICE_ENTRY_DELETED,    /* of either kind: counts as absent */
    SERVICE_ENTRY_UNREADABLE, /* may be a service: nothing may rely on it */
};

struct service_entry {
    char name[PROFILE_NAME_CAP];
    enum service_entry_state state;
    struct service_definition definition; /* SERVICE only */
    char *reason;                         /* UNREADABLE only; owned */
};

struct service_set {
    struct service_entry *entries; /* owned */
    size_t count;
};

/* 0 when dir, where profile_locate finds profile name, has that very name or
 * does not exist. On a volume that ignores case `Web` finds the directory of
 * `web`, and the two would be one VM with two names, of which the connects of
 * other services and the locks know one: -1 with EEXIST. -1 also when it
 * cannot be told. */
int service_name_spelled(const char *name, const char *dir,
                         char reason[SERVICE_REASON_CAP]);

/* Whether file, the name of something in a profile's directory, is one that
 * Hamn makes for a service and never for a Docker VM: a disk of a service, or
 * what service/record.h and service/launchd.h write. Without logs. */
int service_file_name(const char *file);

/* Whether profile name is a service although its config.yaml does not say so
 * any more, with the reason why it cannot be read. The file was damaged: it is
 * no valid Docker configuration either, and beside it is a file of
 * service_file_name. 0 for a definition that says its kind, whether or not the
 * rest is valid, and without a config.yaml. Reads only. */
int service_kind_lost(const char *name, char reason[SERVICE_REASON_CAP]);

/* Every profile directory of ~/.hamn that has a config.yaml or is deleted,
 * under the spelling the directory has. Creates nothing; no ~/.hamn is an
 * empty set. An answer to rely on needs the registration lock. -1 only when
 * the list itself cannot be made; the set is then empty. */
int service_set_read(struct service_set *set, char reason[SERVICE_REASON_CAP]);
void service_set_free(struct service_set *set);

/* Whether candidate may be registered beside the others; an entry with its
 * name is what it replaces. Pure. Refuses, in this order: another profile that
 * cannot be read (its address and connections are unknown); a target that does
 * not exist, is deleted or is a Docker profile; a listen address that another
 * service has; an atLogin service that connects to one that is not, on either
 * side; and a cycle of connections, whose path the reason names. */
int service_set_check(const struct service_set *set,
                      const struct service_definition *candidate,
                      char reason[SERVICE_REASON_CAP]);

/* The services that name connects to, those that these connect to, and so on,
 * each once and after its own targets, without name itself: the order in which
 * vm start opens them. -1 for a missing service or a cycle. */
int service_set_targets(const struct service_set *set, const char *name,
                        struct service_list *names,
                        char reason[SERVICE_REASON_CAP]);

/* The services whose connects holds name, which vm delete must not remove. -1
 * also when a profile cannot be read and might be one of them. */
int service_set_users(const struct service_set *set, const char *name,
                      struct service_list *names,
                      char reason[SERVICE_REASON_CAP]);

/* The exclusive lock on ~/.hamn/.locks/.services.lock, which everything that
 * changes a definition, or removes converted images and root disks, holds from
 * before it reads the set until it is done. Two registrations that are fine
 * one by one could otherwise make a cycle together. Order: registration,
 * lifecycle, mutation, admission.
 * Taking it creates the file, so take it only for a service. While another
 * holds it, says so once (logmsg) and polls every 100 ms without a deadline: an
 * image conversion can hold it for minutes. -1 with errno, ECANCELED after
 * proc_cancelled. The descriptor is close-on-exec. */
struct service_registration_lock {
    int fd; /* -1 when not held */
};
int service_registration_lock_acquire(struct service_registration_lock *lock);
void service_registration_lock_release(struct service_registration_lock *lock);

#endif
