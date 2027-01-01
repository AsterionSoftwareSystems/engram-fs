/* SPDX-License-Identifier: GPL-2.0 */
/*
 * inode.h — Inode operations for Engram filesystem.
 *
 * Sprint 14.3: Read-only inode + directory support.
 * Sprint 14.4: File read support.
 */

#ifndef _ENGRAM_INODE_H
#define _ENGRAM_INODE_H

#include <linux/fs.h>

/* Root inode number */
#define ENGRAM_ROOT_INO 1

/* Alloc/free for VFS super_operations */
struct inode *engram_alloc_inode(struct super_block *sb);
void engram_free_inode(struct inode *inode);

/* Read inode by ID from the on-disk B-tree */
struct inode *engram_iget(struct super_block *sb, u64 ino);

/* Xattr read support */
extern const struct xattr_handler * const engram_xattr_handlers[];
ssize_t engram_listxattr(struct dentry *dentry, char *buffer, size_t size);

#endif /* _ENGRAM_INODE_H */
