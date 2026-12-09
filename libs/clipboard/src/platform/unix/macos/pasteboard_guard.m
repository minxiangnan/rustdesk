#import <AppKit/AppKit.h>
#include <stdbool.h>
#include <string.h>

bool rustdesk_pasteboard_has_type(const char *type, bool *present) {
    @autoreleasepool {
        @try {
            NSString *wanted = [NSString stringWithUTF8String:type];
            for (NSPasteboardItem *item in [[NSPasteboard generalPasteboard] pasteboardItems]) {
                if ([[item types] containsObject:wanted]) {
                    *present = true;
                    return true;
                }
            }
            *present = false;
            return true;
        } @catch (id exception) {
            return false;
        }
    }
}

// Calls body(context) inside @try. Returns false when that raised, and then
// describes the exception in description when there is room for it.
bool rustdesk_call_catching_appkit_exceptions(
    void (*body)(void *),
    void *context,
    char *description,
    size_t description_capacity
) {
    @autoreleasepool {
        @try {
            body(context);
            return true;
        } @catch (id exception) {
            if (description != NULL && description_capacity > 0) {
                description[0] = '\0';
                NSString *text;
                if ([exception isKindOfClass:[NSException class]]) {
                    text = [NSString stringWithFormat:@"%@: %@", [exception name], [exception reason]];
                } else {
                    text = [NSString stringWithFormat:@"%@", exception];
                }
                strlcpy(description, text.UTF8String ?: "", description_capacity);
            }
            return false;
        }
    }
}
