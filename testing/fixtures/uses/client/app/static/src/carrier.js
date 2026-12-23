export const read = (record) => {
    const { carrier, name } = record.data; // carrier:possible
    return [carrier, name]; // carrier:possible
};
