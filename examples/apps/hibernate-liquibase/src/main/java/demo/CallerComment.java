package demo;

import org.hibernate.resource.jdbc.spi.StatementInspector;

/**
 * Appends the line of the application that sent a statement, for Weir to show.
 * Use it in tests only: walking the stack is slow, and a different comment on
 * each call keeps statements from being reused.
 */
public class CallerComment implements StatementInspector {
    private final String packagePrefix;

    public CallerComment(String packagePrefix) {
        this.packagePrefix = packagePrefix;
    }

    @Override
    public String inspect(String sql) {
        return StackWalker.getInstance().walk(frames -> frames
                .filter(f -> f.getClassName().startsWith(packagePrefix))
                .filter(f -> !f.getClassName().equals(CallerComment.class.getName()))
                .findFirst()
                .map(f -> sql + " /*source_location='" + f.getFileName() + "%3A" + f.getLineNumber() + "'*/")
                .orElse(sql));
    }
}
