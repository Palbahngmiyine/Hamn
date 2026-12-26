#ifndef HAMN_PRINTF_FORMAT_H
#define HAMN_PRINTF_FORMAT_H

/* HAMN_PRINTF(2, 3) before a declaration: argument 2 is a printf format for
 * the arguments from 3 on, which the compiler then checks. cl.exe has no such
 * check. */
#if defined(__GNUC__)
#define HAMN_PRINTF(text, first) __attribute__((format(printf, text, first)))
#else
#define HAMN_PRINTF(text, first)
#endif

#endif
