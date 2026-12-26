#ifndef HAMN_INSTALLATION_H
#define HAMN_INSTALLATION_H

#include <limits.h>

/*
 * Where this hamn is installed. The installer keeps each version, called a
 * generation, in DATADIR/.hamn-generations/<sha256>-<6 letters or digits>/, and
 * BINDIR/hamn is a symbolic link to bin/hamn of the active one
 * (control/install_support/generation.rs). Reads only; single-threaded like
 * its callers.
 */

/* Whether name is that of a generation's directory. */
int installation_generation_name_valid(const char *name);

/* The path this process was called by (cli_invocation_path), made absolute and
 * looked up in PATH when it has no slash; links are not followed. 0, or -1
 * when nothing is there. */
int installation_invocation(char path[PATH_MAX]);

enum installation_program {
    INSTALLATION_NONE = -1,   /* errno; path is "" */
    /* The link an upgrade changes, so what is started by it later is the
     * version that is active then. */
    INSTALLATION_LINK = 0,
    /* This very file: a build that was not installed, or a generation that
     * was not called by its link. An upgrade does not reach it. */
    INSTALLATION_FILE = 1,
};

/* The absolute path by which another program, such as launchd, starts hamn
 * from now on. The link counts when it leads to any generation of the DATADIR
 * that this process runs from: a TUI that was open during an upgrade still
 * runs the earlier one. */
enum installation_program installation_program(char path[PATH_MAX]);

#endif
