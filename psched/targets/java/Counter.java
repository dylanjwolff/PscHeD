import java.util.concurrent.atomic.AtomicInteger;

/**
 * A minimal multithreaded program for psched: threads contend on a monitor
 * (synchronized), update an atomic, and hand a token around with
 * wait/notifyAll, then the main thread joins them and checks the totals.
 */
public class Counter {
    static final int THREADS = 4;
    static final int ROUNDS = 50;

    static final Object lock = new Object();
    static int locked = 0;
    static int turn = 0;
    static final AtomicInteger atomic = new AtomicInteger();

    public static void main(String[] args) throws InterruptedException {
        Thread[] threads = new Thread[THREADS];
        for (int i = 0; i < THREADS; i++) {
            final int id = i;
            threads[i] = new Thread(() -> {
                for (int r = 0; r < ROUNDS; r++) {
                    synchronized (lock) {
                        // Take turns: wait until it is this thread's turn.
                        while (turn % THREADS != id) {
                            try {
                                lock.wait();
                            } catch (InterruptedException e) {
                                throw new RuntimeException(e);
                            }
                        }
                        locked++;
                        turn++;
                        lock.notifyAll();
                    }
                    atomic.incrementAndGet();
                }
            });
            threads[i].start();
        }
        for (Thread t : threads) {
            t.join();
        }
        int expected = THREADS * ROUNDS;
        System.out.println("locked=" + locked + " atomic=" + atomic.get() + " expected=" + expected);
        if (locked != expected || atomic.get() != expected) {
            System.exit(1);
        }
    }
}
