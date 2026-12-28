#ifndef HAMN_PROFILE_H
#define HAMN_PROFILE_H

#include <limits.h>
#include <stddef.h>
#include <stdio.h>

#define PROFILE_NAME_CAP 64
/* Capacity of a path that Hamn stores, with the terminating NUL. The same on
 * every system, unlike PATH_MAX: it decides which definition is valid. */
#define PROFILE_PATH_CAP 1024
#define PROFILE_MAX_MOUNTS 16
#define PROFILE_MAX_HOOKS 16
#define PROFILE_HOOK_COMMAND_CAP 1024

struct profile_mount {
    char location[PROFILE_PATH_CAP];
    char mount_point[PROFILE_PATH_CAP];
    int writable;
};

struct profile_hook {
    char stage[16];
    char command[PROFILE_HOOK_COMMAND_CAP];
    unsigned timeout_seconds;
    int warn;
};

#define PROFILE_DEFINITION_KIND "Profile"
/* What the one VM of a profile runs. */
enum profile_kind {
    PROFILE_KIND_DOCKER = 0, /* kind: Profile; its config.yaml has no kind */
    PROFILE_KIND_SERVICE,    /* kind: Service (service/definition.h) */
};

/* A profile owns one VM at ~/.hamn/<name>, and a Docker one its Docker
 * socket there. For a service this holds name, dir, kind, cpus and mem_mib,
 * which locks, the VM probe and admission need, and the settings of a Docker
 * VM are 0: struct service_definition holds the rest. */
struct profile {
    char name[PROFILE_NAME_CAP];
    char dir[PROFILE_PATH_CAP];
    enum profile_kind kind; /* no setting: profile_diff ignores it */
    unsigned cpus;
    unsigned mem_mib;
    unsigned disk_gib;
    int mount_home;
    int home_read_only;
    int mount_inotify;
    char docker_daemon_json[4096];
    /* Rosetta support was removed. config.yaml still reads and writes the
     * setting, so a profile that an earlier Hamn stored with rosetta: true
     * stays readable: it can be listed, stopped, reset, deleted and
     * corrected. vm start, vm create, vm configure and vm apply refuse a
     * profile that would keep it true (PROFILE_ROSETTA_REMOVED_FORMAT). */
    int rosetta;
    int nested_virtualization;
    int ssh_agent;
    struct profile_mount mounts[PROFILE_MAX_MOUNTS];
    size_t mount_count;
    struct profile_hook hooks[PROFILE_MAX_HOOKS];
    size_t hook_count;
};

/* The settings config.yaml stores, in the order it lists them. */
enum profile_setting {
    PROFILE_SETTING_CPUS,
    PROFILE_SETTING_MEMORY_MIB,
    PROFILE_SETTING_DISK_GIB,
    PROFILE_SETTING_MOUNT_HOME,
    PROFILE_SETTING_HOME_READ_ONLY,
    PROFILE_SETTING_MOUNT_INOTIFY,
    PROFILE_SETTING_DOCKER_DAEMON_JSON,
    PROFILE_SETTING_ROSETTA,
    PROFILE_SETTING_NESTED_VIRTUALIZATION,
    PROFILE_SETTING_SSH_AGENT,
    PROFILE_SETTING_MOUNTS,
    PROFILE_SETTING_PROVISION,
    PROFILE_SETTING_COUNT
};

/* How a stored rosetta: true is refused: a printf format that takes the
 * profile name twice. */
#define PROFILE_ROSETTA_REMOVED_FORMAT \
    "profile %s sets rosetta: true, but Rosetta support was removed; " \
    "vm configure --profile %s --rosetta false --yes clears it"

/* Capacity, with the terminating NUL, of the reason for a refused profile. */
#define PROFILE_REASON_CAP 256

/* The largest profile definition, in bytes: the limit of config.yaml. */
#define PROFILE_DEFINITION_CAP (64 * 1024)

/* Every setting at its default, with an empty name and dir. */
void profile_defaults(struct profile *profile);
int profile_name_valid(const char *name);
int profile_parse_positive(const char *text, unsigned *value);
/* Docker daemon settings are a strict JSON object that cannot replace
 * Hamn-owned Docker/containerd boundaries. */
int profile_docker_daemon_json_valid(const char *text);

/* Whether canonical absolute path is base itself or below it. */
int profile_path_within(const char *base, const char *path);
/* Whether path is absolute, without empty, "." or ".." parts or a line
 * break. "/" itself counts only with allow_root. Looks at no file. */
int profile_path_normalized(const char *path, int allow_root);
/* The host directories vm start can share. Read only. Return 0 with the
 * resolved source, -1 for an inaccessible directory or one this user does
 * not own. Custom mounts must already be canonical, and writable ones
 * must lie within home_real, the canonical absolute HOME. */
int profile_home_source(const char *home, char source[PROFILE_PATH_CAP]);
int profile_mount_source(const struct profile_mount *mount,
                         const char *home_real,
                         char source[PROFILE_PATH_CAP]);

/* ~/.hamn path. Successful calls return buf. */
const char *hamn_home(char *buf, size_t cap);
/* Opens ~/.hamn, checked as hamn_home checks it, without following a
 * symbolic link at its name: a read-only, close-on-exec directory
 * descriptor that the caller closes, with the path in root, or -1 with
 * errno (ENOENT when ~/.hamn does not exist). */
int hamn_home_open(char root[PROFILE_PATH_CAP]);

/* The kind of profile name from its config.yaml, and nothing else of it: the
 * only place that reads it. For a damaged file that has lost its kind the
 * other files of the profile tell (service_kind_lost in service/definition.h).
 * Creates nothing and takes no lock, so a caller that acts on the answer asks
 * again under the profile's lifecycle lock.
 *   0   *kind is set. A file whose later part is damaged still has its kind,
 *       since a service writes it first; a file without one is a Docker
 *       profile's, whether or not its settings are valid.
 *   -1  errno and reason as for profile_read_existing_reason (ENOENT: the
 *       profile has no config.yaml). EINVAL also stands for a file that
 *       profile_yaml_scan refuses before it meets a kind; every reader
 *       refuses such a file. */
int profile_kind_read(const char *name, enum profile_kind *kind,
                      char reason[PROFILE_REASON_CAP]);

/* profile_read_existing and profile_read_existing_reason accept both kinds:
 * test profile->kind before using a Docker setting. Of a service they check
 * only what struct profile holds. profile_load and the two _explained
 * readers serve operations on a Docker VM, and refuse a service with EINVAL
 * and the reason "it is a service, not a Docker VM". */

/* Create the profile directory (0700), then load config.yaml or defaults. */
int profile_load(struct profile *profile, const char *name);

/* Read an existing profile without creating directories or a configuration. */
int profile_read_existing(struct profile *profile, const char *name);

/* profile_read_existing that also says why it failed. On -1 errno is as for
 * profile_read_existing (ENOENT: the profile has no config.yaml) and reason
 * holds a NUL-terminated explanation: the rule config.yaml breaks, or the
 * error text. A reason can quote the file, so it holds printable ASCII only;
 * any other byte is replaced with '?'. On 0 reason is empty. */
int profile_read_existing_reason(struct profile *profile, const char *name,
                                 char reason[PROFILE_REASON_CAP]);

/* How a stored configuration that cannot be read is reported: a printf
 * format that takes the profile name and the reason. */
#define PROFILE_UNREADABLE_FORMAT \
    "cannot read the configuration of profile %s: %s"

/* What a command for Docker VMs says about a service: a printf format that
 * takes the profile name. */
#define PROFILE_IS_SERVICE_FORMAT \
    "profile %s is a service, not a Docker VM; its settings are in its " \
    "definition and change with vm apply"

/* Capacity, with the terminating NUL, of the sentence below: its longest
 * text, the longest name and the longest reason. */
#define PROFILE_FAILURE_CAP (PROFILE_NAME_CAP + PROFILE_REASON_CAP + 64)

/* profile_read_existing for an operation that reports its failure. On -1
 * errno is as for profile_read_existing and failure holds the sentence to
 * report, NUL-terminated printable ASCII:
 *   "invalid profile name" for a name that names no profile;
 *   "profile <name> does not exist" when it has no config.yaml (ENOENT);
 *   PROFILE_IS_SERVICE_FORMAT for a service;
 *   PROFILE_UNREADABLE_FORMAT, with the reason of
 *   profile_read_existing_reason, for every other failure.
 * On 0 failure is empty. */
int profile_read_existing_explained(struct profile *profile, const char *name,
                                    char failure[PROFILE_FAILURE_CAP]);

/* profile_load for an operation that reports its failure, with the same
 * sentences. A profile without config.yaml is no failure here: it loads with
 * the defaults. A profile directory that cannot be created is reported as
 * "cannot create profile <name>: <error text>", because there was no
 * configuration to read. */
int profile_load_explained(struct profile *profile, const char *name,
                           char failure[PROFILE_FAILURE_CAP]);

/* The bytes of config.yaml of profile, whose dir is set: *text owns length
 * bytes, at most PROFILE_DEFINITION_CAP, and a terminating NUL. Returns 0, or
 * -1 with *text NULL, errno (ENOENT: there is none) and, when errno does not
 * say it, the reason, which is left alone otherwise. */
int profile_config_read(const struct profile *profile, char **text,
                        size_t *length, char reason[PROFILE_REASON_CAP]);

/* What a walk over a YAML document finds in its root mapping. */
struct profile_yaml_root {
    enum profile_kind kind; /* SERVICE for a plain or quoted `Service` */
    int has_kind;           /* a kind key was met, whatever its value */
    int is_docker;          /* it is PROFILE_DEFINITION_KIND */
    unsigned cpus;          /* 0 when absent or not a positive integer */
    unsigned mem_mib;       /* memoryMiB, likewise */
};

/* Checks what every YAML text of Hamn must be: exactly one document, no
 * anchor, alias, tag or tag directive, nested at most PROFILE_YAML_DEPTH
 * deep. Returns 0, or -1 with errno (EINVAL or ENOMEM) and the reason. *root
 * is filled on every return, after a failure from what came before it. Keys
 * may come in any order. */
#define PROFILE_YAML_DEPTH 16
int profile_yaml_scan(const char *text, size_t length,
                      struct profile_yaml_root *root,
                      char reason[PROFILE_REASON_CAP]);

/* Parse a profile definition: the document that `vm apply` reads. It is one
 * YAML mapping with exactly these keys, all required:
 *
 *     apiVersion: hamn/v1
 *     kind: Profile
 *     metadata:
 *       name: <profile name>
 *     spec: <the mapping of config.yaml>
 *
 * spec is read by the parser of config.yaml, with the same strictness: a key
 * it leaves out takes its default. text holds length bytes, at most
 * PROFILE_DEFINITION_CAP, and need not be NUL-terminated. On 0 profile holds
 * the settings and the name; dir is empty until profile_locate. On -1 errno
 * is EINVAL (ENOMEM when the parser ran out of memory, which says nothing
 * about the definition), profile must not be used, and reason
 * says why, as profile_read_existing_reason does. Reads no file and no
 * environment. */
int profile_definition_parse(const char *text, size_t length,
                             struct profile *profile,
                             char reason[PROFILE_REASON_CAP]);

/* Whether profile->dir is a directory of this user that no one else can
 * write: the only kind of directory in which Hamn reads a profile. Returns 1
 * when it is, 0 when it is anything else, a symbolic link included, and -1
 * with errno when it cannot be examined (ENOENT: it does not exist). */
int profile_directory_private(const struct profile *profile);

/* Set profile->dir to ~/.hamn/<profile->name>. Creates nothing. Returns -1
 * with errno EINVAL for an invalid name or when ~/.hamn is not a directory
 * that only this user can write, and ENAMETOOLONG for a path that does not
 * fit. */
int profile_locate(struct profile *profile);

/* Whether profile_save would accept these settings, which it never does for a
 * service. On 0 errno is the one profile_save would refuse them with: EINVAL,
 * EOVERFLOW or EILSEQ. Reads and writes no file. */
int profile_storable(const struct profile *profile);

/* The config.yaml key of a setting, such as "memoryMiB" or
 * "docker.daemonJson"; NULL for a value that is not a setting. */
const char *profile_setting_key(enum profile_setting setting);

/* The settings in which two profiles differ: bit (1u << setting) is set for
 * each, so 0 means equal settings. name and dir are not settings. Booleans
 * compare as true or false. Mounts and provisioning hooks compare entry by
 * entry in order: the position of a mount is its share tag and the position
 * of a hook is its place in the run order. Strings compare byte for byte. */
unsigned profile_diff(const struct profile *a, const struct profile *b);

/* Save config.yaml atomically. Nothing is written, and the result is -1, for
 * settings that break the schema (EINVAL), whose text exceeds 64 KiB
 * (EOVERFLOW), or that hold a character config.yaml cannot carry (EILSEQ): a
 * control character below 0x20 other than tab and the line breaks, or one
 * with which the text would not read back as the same settings, such as
 * DEL, a C1 control or U+0085. Any other failure is that of the write, with
 * its errno. */
int profile_save(const struct profile *profile);

/* p->dir/<file> path. Successful calls return buf. */
const char *profile_path(const struct profile *profile, const char *file,
                         char *buf, size_t cap);

#endif
