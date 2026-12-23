export const read = (record) => {
    const { carrier, name } = record.data; // carrier:possible
    return [carrier, name]; // carrier:possible
};
/* what it is by */ export const by = (record) => record.data.carrier; // carrier:possible
/*
 * the carrier of a parcel
 */
